use super::*;

#[test]
fn helm_keeps_older_hosts_and_explains_the_missing_coverage() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let sock = dir.join("a.sock");
    let _host = host(&sock, true, vec![ServerPush::AgentUpdated(working("a", "first", 4))], vec![], vec![]);
    let window = window_of(vec![local("A", &sock)]);
    assert!(comes_saying(&window, "a", "first", || ()));
    assert!(ask(&window, |app, cx| app.command("helm", cx)), "Helm did not open");
    let names = olo_kit::lint::nodes(&window).into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join(" ");
    assert!(names.contains("Update") && !names.contains("Nothing needs you"), "{names}");
    assert!(ask(&window, |app, _| app.connections.route("A").is_some()));
    ask(&window, |app, cx| app.message(Msg::Go(-1), cx));
    assert!(comes_saying(&window, "a", "first", || ()));
    window.close();
}

use olo_armada_proto::helm::{Frame, Host, Lead, Need, Project, State, Target};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;

type Preview = (std::io::Lines<std::io::BufReader<UnixStream>>, UnixStream);

struct HostFixture {
    silent: Arc<std::sync::atomic::AtomicUsize>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
    version: Arc<std::sync::atomic::AtomicU8>,
    previews: mpsc::Receiver<Preview>,
    entry: HostEntry,
    listings: mpsc::Receiver<UnixStream>,
    marks: mpsc::Receiver<()>,
    attach: Arc<Mutex<Option<mpsc::Receiver<ResponseData>>>>,
    private: mpsc::Receiver<&'static str>,
    /// Project t's agents as it lists them, where a test says; else `a` and `c`.
    agents: Arc<Mutex<Option<Vec<AgentView>>>>,
}

impl HostFixture {
    // Keep the answers to Project independent of Helm. A row may be out
    // of date by the time the person chooses it.
    fn new(id: &'static str, lead: &'static str, path: &std::path::Path) -> Self {
        Self::serving(id, lead, path, 0)
    }

    fn serving(id: &'static str, lead: &'static str, path: &std::path::Path, version: u8) -> Self {
        Self::with_jobs(id, lead, path, version, false)
    }

    fn with_jobs(id: &'static str, lead: &'static str, path: &std::path::Path, version: u8, jobs: bool) -> Self {
        Self::launch(id, lead, path, version, jobs, None)
    }

    fn launch(id: &'static str, lead: &'static str, path: &std::path::Path, version: u8, jobs: bool, preload: Option<mpsc::Receiver<()>>) -> Self {
        let silent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted = silent.clone();
        let more = preload.is_some();
        let gate = Arc::new(Mutex::new(preload));
        let capability = Arc::new(std::sync::atomic::AtomicU8::new(version));
        let advertised = capability.clone();
        let (preview, previews) = mpsc::channel();
        let listener = UnixListener::bind(path).unwrap();
        let (tx, listings) = mpsc::channel();
        let (read, marks) = mpsc::channel();
        let (record, private) = mpsc::channel();
        let attach = Arc::new(Mutex::new(None::<mpsc::Receiver<ResponseData>>));
        let replies = attach.clone();
        let agents = Arc::new(Mutex::new(None::<Vec<AgentView>>));
        let listed = agents.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let end = stopped.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if end.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let accepted = accepted.clone();
                let gate = gate.clone();
                let preview = preview.clone();
                let version = advertised.load(std::sync::atomic::Ordering::Acquire);
                let (replies, listed) = (replies.clone(), listed.clone());
                let (tx, read, record) = (tx.clone(), read.clone(), record.clone());
                std::thread::spawn(move || {
                    let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                    let Some(Ok(first)) = lines.next() else { return };
                    accepted.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    if first.starts_with("HELM_PREVIEW ") {
                        stream.set_read_timeout(Some(WAIT)).unwrap();
                        let _ = preview.send((lines, stream));
                        return;
                    }
                    let mut out = stream;
                    if first.starts_with("HELM ") {
                        let _ = tx.send(out);
                        return;
                    }
                    if first.starts_with("PRESENT ") {
                        let _ = writeln!(out, "{}", serde_json::to_string(&ServerPush::Present { conn: 1 }).unwrap());
                        for _ in lines.map_while(Result::ok) {}
                        return;
                    }
                    let mut status = crate::projects::test_host::status(true);
                    status.presence_channel = true;
                    status.helm = 1;
                    status.helm_preview = version;
                    let mut tree = project("t", "Site", 2);
                    tree.lead = Some(lead.into());
                    for line in std::iter::once(first).chain(lines.map_while(Result::ok)) {
                        let Ok(env) = serde_json::from_str::<RpcEnvelope>(&line) else { break };
                        match &env.request {
                            Request::Hello { .. } => record.send("Hello").unwrap(),
                            Request::AgentList { .. } => record.send("AgentList").unwrap(),
                            Request::ProviderList => record.send("ProviderList").unwrap(),
                            Request::VaultList { .. } => record.send("VaultList").unwrap(),
                            _ => {}
                        }
                        let data = match env.request {
                            Request::PtyAttach { ref handle, .. } | Request::PtyAttachPacked { ref handle, .. } if handle == "c" => {
                                let reply = replies.lock().unwrap().take();
                                if let Some(reply) = reply {
                                    record.send("Attach").unwrap();
                                    let data = reply.recv_timeout(WAIT).unwrap();
                                    record.send("Answer").unwrap();
                                    data
                                } else {
                                    ResponseData::Ok
                                }
                            }
                            Request::ProfileGet { handle } => ResponseData::Profile(UserProfile { handle, ..Default::default() }),
                            Request::Hello { .. } => {
                                ResponseData::Hello { status: status.clone(), profile: Default::default(), trees: vec![tree.clone()], presence: vec![], queued_notifications: vec![] }
                            }
                            Request::DaemonStatus => ResponseData::DaemonStatus(status.clone()),
                            Request::TreeList if more => {
                                let mut second = project("b", "Second", 2);
                                second.lead = Some("lead".into());
                                ResponseData::Trees(vec![tree.clone(), second])
                            }
                            Request::TreeList => ResponseData::Trees(vec![tree.clone()]),
                            Request::AgentList { tree_id: Some(ref id), .. } if id == "b" => {
                                let mut agents = vec![working("lead", "Second", 2), working("gone", "Second", 2)];
                                for a in &mut agents { a.tree_id = "b".into(); }
                                ResponseData::Agents(agents)
                            }
                            Request::PinList { ref tree_id } if tree_id == "b" => {
                                if let Some(wait) = gate.lock().unwrap().take() {
                                    record.send("Preload").unwrap();
                                    wait.recv_timeout(WAIT).unwrap();
                                }
                                ResponseData::Pins(Vec::new())
                            }
                            Request::AgentList { .. } if listed.lock().unwrap().is_some() => ResponseData::Agents(listed.lock().unwrap().clone().unwrap_or_default()),
                            Request::AgentList { .. } => {
                                let mut agents = vec![working("a", id, 2), working("c", id, 2)];
                                if version > 0 {
                                    agents[0].pty_id = Some("pty-1".into());
                                    agents[1].pty_id = Some("pty-2".into());
                                }
                                ResponseData::Agents(agents)
                            }
                            Request::BoardGet { .. } => ResponseData::Board(Vec::new()),
                            Request::JobList { .. } if jobs => {
                                let stopped = JobRecord { status: JobStatus::Cancelled, exit_code: None, ..build(293) };
                                ResponseData::Jobs(vec![stopped, build(292)])
                            }
                            Request::JobHistory { before, .. } if jobs => {
                                use olo_armada_proto::helm::{HistoryPage, Run};
                                let last = before.map_or(291, |(at, _)| at - 1);
                                let runs = (1..=last).rev().take(96).map(|n| Run::from(build(n))).collect::<Vec<_>>();
                                let next = runs.last().filter(|r| r.at > 1).map(|r| (r.at, 1));
                                ResponseData::JobHistory(HistoryPage { runs, before: next })
                            }
                            Request::JobShow { job_id } if jobs && job_id == "run-001" => {
                                record.send("opened oldest").unwrap();
                                ResponseData::Job(build(1))
                            }
                            Request::JobList { .. } => ResponseData::Jobs(Vec::new()),
                            Request::PinList { .. } => ResponseData::Pins(Vec::new()),
                            Request::ActivityMark { .. } => {
                                let _ = read.send(());
                                ResponseData::Ok
                            }
                            _ => ResponseData::Ok,
                        };
                        if writeln!(out, "{}", serde_json::to_string(&RpcReply::ok(env.id, data)).unwrap()).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Self { silent, version: capability, entry: local(id, path), listings, marks, private, previews, attach, stopped, agents }
    }

    fn listing(&self, epoch: &str, lead: &str, note: &str) -> UnixStream {
        let mut stream = self.listings.recv_timeout(WAIT).expect("a passive listing");
        let project = Project {
            tree: "t".into(),
            name: "Site".into(),
            working: 1,
            handles: vec![lead.into()],
            lead: Some(Lead { id: lead.into(), handle: lead.into(), run: Some("pty-1".into()), spawn: Some(7), state: State::Working, note: note.into() }),
            requests: vec![Need { at: 1, by: None, text: "Keep the old build?".into(), target: Target::Pin { name: "release".into(), created: 1 } }],
            ..Default::default()
        };
        send(&mut stream, Frame { epoch: epoch.into(), cursor: 0, host: Some(Host::default()), projects: vec![project], removed: vec![] });
        stream
    }
}

impl Drop for HostFixture {
    fn drop(&mut self) {
        self.stopped.store(true, std::sync::atomic::Ordering::Release);
        let _ = UnixStream::connect(self.entry.socket_path.as_ref().unwrap());
    }
}

fn build(n: i64) -> JobRecord {
    serde_json::from_value(serde_json::json!({
        "job_id":format!("run-{n:03}"), "tree_id":"t", "name":"Build", "command":["private command"],"cwd":"/demo",
        "requested_by":"a", "status":"failed", "created_at":n, "exit_code":if n==291 {2} else {1}
    }))
    .unwrap()
}

#[test]
fn helm_opens_the_oldest_of_290_failures_without_merging_another_exit_or_host() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let a = HostFixture::with_jobs("Office", "a", &dir.join("a.sock"), 0, true);
    let b = HostFixture::with_jobs("Studio", "a", &dir.join("b.sock"), 0, true);
    let window = window_of(vec![a.entry.clone(), b.entry.clone()]);
    let mut stream = a.listings.recv_timeout(WAIT).unwrap();
    let project = Project { tree: "t".into(), name: "Site".into(), history: Some(1), ..Default::default() };
    send(&mut stream, Frame { epoch: "office".into(), cursor: 0, host: Some(Host::default()), projects: vec![project], removed: vec![] });
    let _legacy = b.listing("studio", "a", "Testing");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| {
        app.command("helm", cx);
        app.message(Msg::Helm(helm::Message::Page(helm::Page::History)), cx);
    });
    assert!(comes_to_show(&window, "290 runs loaded"));
    assert!(comes_to_show(&window, "Older hosts"));
    for query in ["cancelled", "canceled", ""] {
        ask(&window, move |app, cx| {
            app.helm.search.update(cx, |field, cx| field.set_text(query.to_owned(), cx));
            app.message(Msg::Helm(helm::Message::Search), cx);
        });
        assert!(comes_to_show(&window, if query.is_empty() { "290 runs loaded" } else { "1 run loaded" }));
        assert!(comes_to_show(&window, "run-293"));
    }
    let node = |words: &str| olo_kit::lint::nodes(&window).into_iter().find(|n| (n.role == "Row" || n.role == "Button") && n.name.as_deref().is_some_and(|s| s.contains(words))).unwrap();
    let click = |words: &str| {
        let row = node(words);
        let at = point(px(row.x + 10.), px(row.y + row.height / 2.));
        ask(&window, move |_, cx| cx.headless_click(at));
    };
    click("run-290");
    assert!(comes_to_show(&window, "Show available runs"));
    click("run-289");
    ask(&window, |_, _| ());
    let y = node("run-289").y;
    // The selected run keeps its ID when only the project or host name changes.
    let renamed = Project { tree: "t".into(), name: "Archive".into(), history: Some(1), ..Default::default() };
    send(&mut stream, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![renamed], removed: vec![] });
    assert!(comes_to_show(&window, "Archive on Office"));
    ask(&window, |app, cx| {
        app.config.hosts.iter_mut().find(|h| h.id == "Office").unwrap().label = "Workshop".into();
        cx.invalidate();
    });
    assert!(comes_to_show(&window, "Archive on Workshop"));
    assert_eq!(node("run-289").selected, Some(true));
    click("Load earlier runs");
    assert!(comes_to_show(&window, "293 recent runs"));
    let chosen = node("run-289");
    assert_eq!((chosen.selected, chosen.y), (Some(true), y));
    assert!(comes_to_show(&window, "Show all 290 runs"));
    click("Show all 290 runs");
    assert!(comes_to_show(&window, "run-287"));
    let press = |key: &'static str| {
        ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
    };
    press("end");
    assert!(comes_to_show(&window, "Run run-001"));
    assert!(a.marks.try_recv().is_err() && b.marks.try_recv().is_err());
    press("enter");
    let guard = std::time::Instant::now() + WAIT;
    while a.private.recv_timeout(guard.saturating_duration_since(std::time::Instant::now())).expect("Open Job did not ask the original host for the selected ID") != "opened oldest" {}
    window.close();
}

fn send(stream: &mut UnixStream, frame: Frame) {
    writeln!(stream, "{}", serde_json::to_string(&frame).unwrap()).unwrap();
}

#[test]
fn helm_lines_up_a_pin_without_an_agent_with_the_latest_activity_heading() {
    use olo_armada_proto::helm::{Milestone, What};
    use olo_kit::words::tr;

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm-activity");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let window = window_of(vec![host.entry.clone()]);
    let mut watch = host.listing("office", "a", "First");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    let project = Project {
        tree: "t".into(),
        name: "Shop".into(),
        working: 1,
        latest: Some(Milestone { seq: 1, at: 1, what: What::Pinned, by: String::new(), text: "Plan".into() }),
        highlight: "Reading every landing".into(),
        ..Default::default()
    };
    send(&mut watch, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![project], removed: vec![] });
    assert!(comes_to_show(&window, "Reading every landing"));
    let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
    window.close();
    let left = |words: &str| lines.iter().find(|line| line.label == words).unwrap_or_else(|| panic!("missing {words:?} in {lines:?}")).left;
    let heading = left(tr("Latest activity"));
    assert_eq!(left(&olo_kit::tr!("{} pinned “{}”", tr("Someone"), "Plan")), heading);
    assert_eq!(left("Reading every landing"), heading);
}

#[test]
fn helm_keeps_a_disconnected_host_but_releases_a_removed_host() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let studio = HostFixture::new("Studio", "a", &dir.join("a.sock"));
    let workshop = HostFixture::new("Workshop", "c", &dir.join("b.sock"));
    let window = window_of(vec![studio.entry.clone(), workshop.entry.clone()]);
    let _first = studio.listing("studio", "a", "Testing");
    let _second = workshop.listing("workshop", "c", "Packing");
    assert!(comes_saying(&window, "a", "Studio", || ()));
    let click = |name: &str| {
        let n = olo_kit::lint::nodes(&window).into_iter().find(|n| matches!(n.role.as_str(), "Segment" | "Tab" | "Button") && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("missing {name}"));
        let at = point(px(n.x + 10.), px(n.y + n.height / 2.));
        ask(&window, move |_, cx| cx.headless_click(at));
    };
    // The Helm is the first place in the location field's menu, over each host's projects.
    let to_helm = || {
        let menu = crate::projects::test_host::open_field(&window, "Switch project").expect("the location field opened no menu");
        assert_eq!(crate::projects::test_host::read_menu(&menu)[..3], ["Helm", "-", "# Studio"]);
        assert!(crate::projects::test_host::choose(&window, "0"), "Helm can't be chosen");
    };
    assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some("Needs You")));
    to_helm();
    assert!(comes_to_show(&window, "Overview"));
    assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Switch project") && n.value.as_deref() == Some("Helm")), "the field doesn't say Helm");
    click("Needs You");
    assert!(comes_to_show(&window, "Keep the old build?"));
    ask(&window, |app, cx| app.message(Msg::Go(-1), cx));
    assert!(comes_saying(&window, "a", "Studio", || ()));
    to_helm();
    assert!(comes_to_show(&window, "Keep the old build?"));
    click("Overview");
    assert!(comes_to_show(&window, "Packing"));
    ask(&window, |app, cx| {
        app.helm.search.update(cx, |s, cx| s.set_text("Site", cx));
        app.message(Msg::Helm(helm::Message::Host(Some("Workshop".into()))), cx);
    });
    assert!(comes_to_show(&window, "Workshop · 1 project"));
    ask(&window, |app, cx| app.message(Msg::HostsUpdated(vec![], Some("Studio".into()), app.config.user.clone(), host_dialog::Change::Disconnect("Workshop".into())), cx));
    assert!(comes_to_show(&window, "Unavailable"));
    let rows = olo_kit::lint::nodes(&window);
    assert!(rows.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some("Workshop") && n.selected == Some(true)));
    assert!(rows.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some("All Hosts") && n.value.as_deref() == Some("2 projects")));
    let remaining = studio.entry.clone();
    ask(&window, move |app, cx| app.message(Msg::HostsUpdated(vec![remaining], Some("Studio".into()), app.config.user.clone(), host_dialog::Change::Save), cx));
    assert!(comes_to_show(&window, "All Hosts · 1 project"));
    assert!(comes_to_show(&window, "Testing"));
    assert_eq!(ask(&window, |app, cx| app.helm.search.read(cx).text(cx).to_owned()), "Site");
    click("Open Project");
    assert!(comes_saying(&window, "a", "Studio", || ()));
    window.close();
}

#[test]
fn helm_filters_old_failures_and_switches_by_host_without_reading_activity() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let home = HostFixture::new("Office", "a", &dir.join("home.sock"));
    let other = HostFixture::new("Studio", "c", &dir.join("other.sock"));
    let window = window_of(vec![home.entry.clone(), other.entry.clone()]);
    let _home = home.listing("office", "a", "First");
    let mut second = other.listing("studio", "c", "Second");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Second"));
    let mut requests: Vec<_> = (0..24).map(|i| Need { at: i, by: None, text: "Finished".into(), target: Target::Job { id: i.to_string(), failed: true } }).collect();
    let mut project = Project { tree: "old".into(), name: "Stopped".into(), stopped: 1, requests: requests.clone(), ..Default::default() };
    send(&mut second, Frame { epoch: "studio".into(), cursor: 1, host: None, projects: vec![project.clone()], removed: vec![] });
    assert!(comes_to_show(&window, "Projects (3)"));
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Needs(true)), cx));
    assert!(comes_to_show(&window, "Projects (2)"));
    assert!(comes_to_show(&window, "Needs You (2)"));
    requests.push(Need { at: 30, by: None, text: "Build".into(), target: Target::Job { id: "live".into(), failed: false } });
    project.requests = requests;
    send(&mut second, Frame { epoch: "studio".into(), cursor: 2, host: None, projects: vec![project], removed: vec![] });
    assert!(comes_to_show(&window, "Needs You (3)"));
    assert!(comes_to_show(&window, "Job input"));

    // Host scope changes the rows while the current page stays selected.
    let press = |key: &'static str| ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
    let host = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some("Studio")).unwrap();
    let at = point(px(host.x + 10.), px(host.y + host.height / 2.));
    ask(&window, move |_, cx| cx.headless_click(at));
    assert!(comes_to_show(&window, "Needs You (2)"));

    // The last host stays visible when the list shrinks to two rows.
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Page(helm::Page::Needs)), cx));
    let short = olo_kit::size(px(1060.), px(386.));
    ask(&window, move |_, cx| cx.resize_window(short));
    let guard = std::time::Instant::now() + WAIT;
    while !ask(&window, move |_, cx| cx.viewport_size() == short && !cx.resize_pending()) {
        assert!(std::time::Instant::now() < guard, "Helm never reached its short layout");
        std::thread::sleep(Duration::from_millis(3));
    }
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Page(helm::Page::Overview)), cx));
    let nodes = olo_kit::lint::nodes(&window);
    for name in ["Office", "Studio"] {
        assert!(nodes.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some(name) && !n.offscreen && n.height == host.height), "{name}");
    }
    press("up");
    assert!(comes_to_show(&window, "Needs You (1)"));
    let nodes = olo_kit::lint::nodes(&window);
    for (role, name) in [("Tab", "Overview"), ("ListItem", "Office")] {
        assert!(nodes.iter().any(|n| n.role == role && n.name.as_deref() == Some(name) && n.selected == Some(true)), "{name}");
    }
    press("up");
    assert!(comes_to_show(&window, "Needs You (3)"));

    ask(&window, |app, cx| app.command("project", cx));
    assert!(comes_saying(&window, "a", "Office", || ()));
    // The location field lists the Helm, then each host over its projects, the one shown
    // checked. Choosing that one again goes nowhere. Switch Project… opens the same menu,
    // and a project chosen under another host goes to that host. Closed, it counts what the
    // other projects need on both hosts, from the Helm's live summary: Studio's two, a
    // request each. (With the Helm a row of this menu, a count kept for hosts with no
    // summary left a request elsewhere unseen until the menu was opened.)
    use crate::projects::test_host::{choose, field_mark, open_field, read_menu};
    assert_eq!(field_mark(&window, "Switch project"), Some(("2".into(), "2 other projects need you".into())));
    let menu = open_field(&window, "Switch project").expect("the location field opened no menu");
    let places = read_menu(&menu);
    assert_eq!(places, ["Helm", "-", "# Office", "✓ Site", "# Studio", "Site", "Stopped", "-", "New Project…", "Manage Hosts…"]);
    assert!(choose(&window, "1"), "the project shown can't be chosen");
    assert!(ask(&window, |app, cx| olo_kit::menu::shown(cx).is_none() && !app.helm.active));
    assert!(comes_saying(&window, "a", "Office", || ()));
    assert!(ask(&window, |app, cx| app.command("project.switch", cx)));
    let again = ask(&window, |_, cx| olo_kit::menu::shown(cx)).expect("Switch Project… opened no menu");
    assert_eq!(read_menu(&again), places, "Switch Project… opened another menu");
    assert!(choose(&window, "2"), "Studio's project can't be chosen");
    assert!(comes_saying(&window, "c", "Studio", || ()));
    ask(&window, |app, cx| app.command("back", cx));
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Needs You (3)"));
    // In the Helm, Switch Project… opens the same field's menu with the Helm's row checked,
    // and Go lists it. (Previously the Helm routed the command to its own pages, which did
    // not handle it, and its Go menu omitted it, so the shortcut did nothing there.)
    assert!(ask(&window, |app, cx| app.command("project.switch", cx)), "Switch Project… is no command in the Helm");
    let in_helm = read_menu(&ask(&window, |_, cx| olo_kit::menu::shown(cx)).expect("Switch Project… opened no menu in the Helm"));
    let plain = |rows: &[String]| rows.iter().map(|row| row.trim_start_matches("✓ ").to_owned()).collect::<Vec<_>>();
    assert_eq!((in_helm[0].as_str(), plain(&in_helm)), ("✓ Helm", plain(&places)), "the Helm's menu of places");
    assert!(choose(&window, "0") && ask(&window, |app, cx| olo_kit::menu::shown(cx).is_none() && app.helm.active), "the Helm's own row left the Helm");
    let listed = ask(&window, |app, cx| app.menus(cx).iter().flat_map(|m| m.entries(crate::APP_ID).entries).find(|e| e.command == "project.switch").map(|e| e.enabled));
    assert_eq!(listed, Some(true), "the Helm's Go menu and Switch Project…");
    assert!(home.marks.try_recv().is_err() && other.marks.try_recv().is_err());
    window.close();
}

#[test]
fn helm_shows_a_whole_project_and_aligns_requests_in_the_middle_third() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm-third");
    let host = HostFixture::new("North Shore Garden Supply", "a", &dir.join("office.sock"));
    let window = window_of(vec![host.entry.clone()]);
    let _watch = host.listing("office", "a", "Testing");
    assert!(comes_saying(&window, "a", "North Shore", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Keep the old build?"));
    let size = olo_kit::size(px(1254.), px(223.));
    ask(&window, move |_, cx| cx.resize_window(size));
    olo_kit::lint::until_drawn(&window, "Helm in the middle third", move |_, cx| !cx.resize_pending() && cx.viewport_size() == size);
    let row = || olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Row" && !n.offscreen && n.name.as_deref().is_some_and(|s| s.contains("Site"))).expect("the project row");
    let project = row();
    assert!(project.height >= 2. * m::LIST_ROW - 0.5, "the host and latest activity are cut off: {project:?}");

    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Page(helm::Page::Needs)), cx));
    assert!(comes_to_show(&window, "Keep the old build?"));
    let baselines = |label: &str| {
        let request = row();
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
        let at = |label: &str| {
            lines
                .iter()
                .find(|line| line.baseline >= request.y && line.baseline <= request.y + request.height && line.label.starts_with(label))
                .unwrap_or_else(|| panic!("missing {label} in {lines:?}"))
                .baseline
        };
        (at(label), at(olo_kit::words::tr("Pin review")))
    };
    let (project, request) = baselines("Site");
    assert_eq!(project, request);

    // A horizontal half has room for the host under the project. At
    // fractional scales the first row sometimes stayed on one line.
    let half = olo_kit::size(px(1254.), px(357.));
    ask(&window, move |_, cx| cx.resize_window(half));
    olo_kit::lint::until_drawn(&window, "Helm in a horizontal half", move |_, cx| !cx.resize_pending() && cx.viewport_size() == half);
    for scale in [1.25, 1.5] {
        ask(&window, move |_, cx| cx.set_headless_scale(scale));
        olo_kit::lint::until_drawn(&window, "the Helm scale", move |_, cx| !cx.resize_pending() && cx.scale_factor() == scale);
        let (host, request) = baselines("North Shore");
        assert!(host > request, "the host needs its own line below the centered request at {scale}×");
    }
    window.close();
}

#[test]
fn helm_keeps_the_selected_pin_action_in_the_footer_when_tiled_to_a_half() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let window = window_of(vec![host.entry.clone()]);
    let _watch = host.listing("office", "a", "Testing");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Keep the old build?"));
    let request = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("Pin review"))).unwrap();
    let point = point(px(request.x + 20.), px(request.y + 8.));
    ask(&window, move |_, cx| cx.headless_click(point));
    assert!(comes_to_show(&window, "Open Pin"));
    assert!(ask(&window, |app, _| app.helm.active && !app.navigation.waiting_for_test()));

    // Read the first layout at the new size. A review would redraw the
    // window and put the button back before we got to see it.
    let half = olo_kit::size(px(618.), px(753.));
    ask(&window, move |_, cx| cx.resize_window(half));
    let guard = std::time::Instant::now() + WAIT;
    while !ask(&window, move |_, cx| cx.viewport_size() == half) {
        assert!(std::time::Instant::now() < guard, "the window never reached a half");
    }
    let nodes = olo_kit::lint::nodes(&window);
    window.close();

    let pin = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Open Pin")).expect("Open Pin button");
    assert!(pin.width > 0. && pin.x + pin.width <= 618. && pin.y > 690. && pin.y + pin.height <= 753., "Open Pin left the footer at {pin:?}");
}

#[test]
fn helm_keeps_the_top_host_through_two_reloads_before_its_projects_arrive() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let a = HostFixture::new("Office", "a", &dir.join("a.sock"));
    let b = HostFixture::new("Studio", "c", &dir.join("b.sock"));
    let open = |state: Option<String>| {
        let mut config = ClientConfig { active_host_id: Some("Office".into()), hosts: vec![a.entry.clone(), b.entry.clone()], ..Default::default() };
        config.user.handle = "dana".into();
        olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 640., 400.), move |cx| ArmadaApp::with_config(state.as_ref().map(|s| serde_json::from_str(s).unwrap()), config, cx))
    };
    let list = |host: &HostFixture, count: usize| {
        let mut stream = host.listings.recv_timeout(WAIT).expect("a passive listing");
        let projects = (0..count).map(|i| Project { tree: i.to_string(), name: format!("{} Project {i}", host.entry.id), ..Default::default() }).collect();
        send(&mut stream, Frame { epoch: "first".into(), cursor: 0, host: Some(Host::default()), projects, removed: vec![] });
        stream
    };
    let heading = |w: &WindowHandle<ArmadaApp>, host: &str| olo_kit::lint::nodes(w).into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with(host))).unwrap();
    let window = open(None);
    let _office = list(&a, 2);
    let _studio = list(&b, 12);
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Projects (14)"));
    let first = heading(&window, "Office");
    let at = point(px(first.x + 10.), px(first.y + 10.));
    let scroll = |w: &WindowHandle<ArmadaApp>, offset: f32| {
        let down = heading(w, "Studio").y - first.y + offset;
        ask(w, move |_, cx| cx.headless_wheel(at, point(px(0.), px(down)))).recv_timeout(WAIT).expect("the wheel reached the list");
        let top = heading(w, "Studio");
        assert_eq!((top.y, top.height), (first.y, first.height - offset));
    };
    scroll(&window, 2.);
    let save = |w: &WindowHandle<ArmadaApp>| ask(w, |app, cx| app.save_state(cx).unwrap());
    let saved = save(&window);
    window.close();

    // v16 saved host headings in the list and could keep their keys in a visit.
    // A heading that no longer exists must not discard the rest of the window.
    let mut old: serde_json::Value = serde_json::from_str(&saved).unwrap();
    let group = serde_json::json!({"host":"Studio","tree":"","link":"Group"});
    let nav = &mut old["navigation"];
    nav.as_object_mut().unwrap().remove("other_mode");
    let index = nav["at"].as_u64().unwrap() as usize;
    let visit = &mut nav["places"][index];
    visit["source"] = group.clone();
    let helm = visit["helm"].as_object_mut().unwrap();
    helm.remove("history");
    helm.remove("page");
    helm.insert("query".into(), "Studio".into());
    helm.get_mut("projects").unwrap()["first"] = group.clone();
    helm.get_mut("projects").unwrap()["selected"] = group;
    old["message_drafts"] = serde_json::json!({"a":"keep this draft"});
    let upgraded: SavedWindowState = serde_json::from_str(&old.to_string()).unwrap();
    assert_eq!(upgraded.message_drafts["a"], "keep this draft");
    let upgraded = serde_json::to_value(upgraded).unwrap();
    let visit = &upgraded["navigation"]["places"][index];
    assert_eq!(visit["helm"]["query"], "Studio");
    assert_eq!(visit["source"]["link"], "Unavailable");
    assert_eq!(visit["helm"]["projects"]["first"]["link"], "Unavailable");

    // The empty list fits. A second upgrade here must keep the two
    // points scrolled into Studio even though nothing can scroll yet.
    let window = open(Some(saved));
    let _held = [&a, &b].map(|host| host.listings.recv_timeout(WAIT).expect("the second watch"));
    assert!(comes_to_show(&window, "Projects (0)"));
    let saved = save(&window);
    window.close();
    for offset in [None, Some(9.)] {
        let window = open(Some(saved.clone()));
        let _studio = list(&b, 12);
        assert!(comes_to_show(&window, "Projects (12)"));
        if let Some(by) = offset {
            scroll(&window, by);
        }
        let _office = list(&a, 2);
        assert!(comes_to_show(&window, "Projects (14)"));
        let restored = heading(&window, "Studio");
        assert_eq!((restored.y, restored.height), (first.y, first.height - offset.unwrap_or(2.)), "reload lost the top host and its offset");
        window.close();
    }
}

#[test]
fn a_held_project_refreshes_after_attach_or_its_deadline() {
    use helm::{Key, Link, Message};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("refresh");
    let host = HostFixture::new("Studio", "c", &dir.join("studio.sock"));
    let window = window_of(vec![host.entry.clone()]);
    let _listing = host.listing("studio", "c", "Packing");
    assert!(comes_saying(&window, "a", "Studio", || ()));
    for outcome in ["snapshot", "failure", "deadline"] {
        ask(&window, |app, cx| app.command("helm", cx));
        assert!(comes_to_show(&window, "Packing"));
        for _ in host.private.try_iter() {}
        let (answer, reply) = mpsc::channel();
        *host.attach.lock().unwrap() = Some(reply);
        ask(&window, |app, cx| {
            app.message(Msg::Helm(Message::Open(Key { host: "Studio".into(), tree: "t".into(), link: Link::Project(Some("c".into())) })), cx);
        });
        let next = || host.private.recv_timeout(WAIT).unwrap();
        assert_eq!(next(), "Attach");
        if outcome == "deadline" {
            // Fire the window's deadline while the terminal pipe still waits.
            ask(&window, |app, cx| app.refresh_visited_project(cx));
            assert_eq!(next(), "AgentList");
            answer.send(ResponseData::Ok).unwrap();
        } else {
            answer.send(if outcome == "snapshot" {
                ResponseData::PtyAttached { pty_id: "live".into(), snapshot: b"Ready".to_vec(), cols: 80, rows: 24, seq: Some(1), ended: false }
            } else {
                ResponseData::Ok
            }).unwrap();
            assert_eq!(next(), "Answer");
            assert_eq!(next(), "AgentList");
        }
        while next() != "VaultList" {}
    }
    window.close();
}

#[test]
fn helm_opens_the_active_host_after_it_reconnects_in_the_background() {
    use helm::{Key, Link, Message};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm-reconnect");
    let host = HostFixture::new("Office", "a", &dir.join("a.sock"));
    let window = window_of(vec![host.entry.clone()]);
    let _before = host.listing("before", "a", "Testing");
    assert!(comes_saying(&window, "a", "Office", || ()));
    // Leave Project between the lost connection and the host's next answer.
    ask(&window, |app, cx| {
        let generation = app.connections.generation("Office").unwrap();
        app.message(Msg::HostLost("Office".into(), generation, String::new()), cx);
        app.command("helm", cx);
    });
    let _after = host.listing("after", "a", "Packaging");
    assert!(comes_to_show(&window, "Packaging"));
    ask(&window, |app, cx| {
        app.message(Msg::Helm(Message::Open(Key { host: "Office".into(), tree: "t".into(), link: Link::Project(Some("a".into())) })), cx);
    });
    olo_kit::lint::until_drawn(&window, "the visit to Office", |app, _| !app.navigation.waiting_for_test());
    assert!(ask(&window, |app, _| !app.helm.active && app.conn.is_some() && app.current_agent_ref().is_some_and(|a| a.handle == "a")), "Project stayed disconnected");
    window.close();
}

#[test]
fn helm_replaces_only_the_interrupted_hosts_rows_and_jumps_once() {
    use helm::{Key, Link, Message};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let a = HostFixture::new("Office", "a", &dir.join("a.sock"));
    let b = HostFixture::new("Studio", "c", &dir.join("b.sock"));
    let (started, helpers) = mpsc::channel();
    crate::transport::test_roads::shell_answers(&dir.join("b.sock"), move |cmd| {
        if cmd.starts_with("uname -sm") {
            let _ = started.send("helper");
            (true, "olo-helper-there".into())
        } else if cmd.contains("--protocol") {
            let _ = started.send("protocol");
            (true, "{}".into())
        } else {
            (true, "none".into())
        }
    });
    let window = window_of(vec![a.entry.clone(), b.entry.clone()]);
    let _first = a.listing("office", "a", "Testing");
    let mut second = b.listing("studio", "a", "Packing");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Packing"));
    assert!(comes_to_show(&window, "Needs You (2)"));
    let click = |link| {
        ask(&window, move |app, cx| {
            app.message(Msg::Helm(Message::Open(Key { host: "Studio".into(), tree: "t".into(), link })), cx);
        })
    };
    let wait = |check: fn(&ArmadaApp) -> bool| {
        let guard = std::time::Instant::now() + WAIT;
        while !ask(&window, move |app, _| check(app)) {
            assert!(std::time::Instant::now() < guard, "Helm visit did not finish");
        }
    };
    click(Link::Request(Target::Pin { name: "release".into(), created: 1 }));
    wait(|app| !app.navigation.waiting_for_test());
    assert!(ask(&window, |app, _| app.helm.active), "a deleted pin opened Project");
    click(Link::Project(Some("a".into())));
    wait(|app| !app.navigation.waiting_for_test());
    assert!(ask(&window, |app, _| app.helm.active), "the old lead inherited a click");
    for (epoch, cursor, note) in [("studio", 2, "Signing"), ("restart", 1, "Checking")] {
        send(&mut second, Frame { epoch: epoch.into(), cursor, host: None, projects: Vec::new(), removed: vec!["t".into()] });
        second = b.listing(epoch, "c", note);
        assert!(comes_to_show(&window, note));
        assert!(comes_to_show(&window, "Testing"));
    }
    drop(second);
    let recovery = b.listings.recv_timeout(WAIT).expect("a fresh listing after socket loss");
    drop(recovery);
    assert!(comes_to_show(&window, "Reconnect"));
    assert!(ask(&window, |app, _| {
        let (book, _) = app.connections.helm("Studio").unwrap();
        book.projects.iter().all(|p| p.name == "Site" && p.lead.is_none() && p.requests.is_empty() && p.working == 0)
    }));
    click(Link::Reconnect);
    let mut reconnected = b.listing("new", "c", "Restored");
    assert!(comes_to_show(&window, "Restored"));
    for _ in 0..3 {
        ask(&window, |app, cx| {
            assert!(app.countdown_timer.is_none() && app.elevation_timer.is_none());
            cx.invalidate();
        });
    }
    assert!(a.listings.try_recv().is_err() && b.listings.try_recv().is_err());
    ask(&window, |app, cx| {
        app.message(Msg::Helm(Message::Host(Some("Studio".into()))), cx);
        app.message(Msg::Helm(Message::Fold), cx);
    });
    assert!(comes_to_show(&window, "Needs You (1)"));
    let stopped = Project {
        tree: "older".into(),
        name: "Archive".into(),
        stopped: 2,
        requests: vec![Need { at: 2, by: None, text: "Keep this copy?".into(), target: Target::Decision { id: "save".into() } }],
        ..Default::default()
    };
    send(&mut reconnected, Frame { epoch: "new".into(), cursor: 1, host: None, projects: vec![stopped], removed: vec![] });
    assert!(comes_to_show(&window, "Needs You (2)"));
    assert!(comes_to_show(&window, "Archive"));
    assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains("Keep this copy?"))), "a new request unfolded the list");
    let saved = ask(&window, |app, cx| app.helm.saved(cx));
    let at_studio = |app: &ArmadaApp| !app.helm.active && app.connected_host_id.as_deref() == Some("Studio") && app.selected_agent.as_deref() == Some("c") && app.tab == MainTab::Agent;
    ask(&window, move |app, cx| {
        app.message(Msg::Helm(Message::Open(Key { host: "Studio".into(), tree: "t".into(), link: Link::Project(Some("c".into())) })), cx);
        assert!(at_studio(app), "Open Project waited for the network");
    });
    ask(&window, |app, cx| app.command("back", cx));
    assert!(comes_to_show(&window, "Needs You (2)"));
    assert_eq!(ask(&window, |app, cx| app.helm.saved(cx)), saved);
    let state = ask(&window, |app, cx| app.save_state(cx).unwrap());
    assert!(!state.contains("Keep this copy?") && !state.contains("Restored"), "Helm wrote host previews to the reload file");
    ask(&window, move |app, cx| {
        app.command("forward", cx);
        assert!(at_studio(app), "Forward waited for the network");
    });
    window.close();

    assert!(a.marks.try_recv().is_err() && b.marks.try_recv().is_err());
    // A fresh listener records only the new window's calls. Keep the
    // same paths because a saved visit checks the host's address.
    drop((a, b));
    std::fs::remove_file(dir.join("a.sock")).unwrap();
    std::fs::remove_file(dir.join("b.sock")).unwrap();
    let a = HostFixture::new("Office", "a", &dir.join("a.sock"));
    let b = HostFixture::new("Studio", "c", &dir.join("b.sock"));
    let mut config = ClientConfig { active_host_id: Some("Studio".into()), hosts: vec![a.entry.clone(), b.entry.clone()], ..Default::default() };
    config.user.handle = "dana".into();
    let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(Some(serde_json::from_str(&state).unwrap()), config, cx));
    let _office = a.listing("office", "a", "Office draft");
    let _studio = b.listing("new", "c", "After reload");
    assert!(comes_to_show(&window, "After reload"));
    assert!(comes_to_show(&window, "Needs You (1)"), "reload lost the host filter");
    assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains("Keep the old build?"))), "reload unfolded the requests");
    assert!(a.marks.try_recv().is_err() && b.marks.try_recv().is_err());
    for host in [&a, &b] {
        let opened: Vec<_> = host.private.try_iter().collect();
        assert!(opened.contains(&"AgentList") && opened.contains(&"VaultList") && opened.contains(&"ProviderList"), "the host did not preload its lists");
        assert!(!opened.contains(&"Hello"), "background loading drained notifications");
    }
    // Back put Studio ahead of Helm in history. Project must resume
    // Studio after the reload, even though Office came before Helm.
    ask(&window, move |app, cx| {
        app.command("project", cx);
        assert!(at_studio(app), "Project waited for another reply before it could draw Studio");
    });
    assert!(comes_saying(&window, "c", "Studio", || ()));
    assert!(a.private.try_recv().is_err(), "a visit to Studio opened Office");
    let guard = std::time::Instant::now() + WAIT;
    while helpers.recv_timeout(guard.saturating_duration_since(std::time::Instant::now())).unwrap() != "protocol" {}
    for _ in helpers.try_iter() {}
    let before = ask(&window, |app, _| app.term_sync.attachment());
    for tab in [MainTab::Board, MainTab::Screens] {
        ask(&window, move |app, cx| app.message(Msg::SelectTab(tab.index()), cx));
    }
    for command in ["back", "forward", "helm", "project"] {
        ask(&window, move |app, cx| app.command(command, cx));
    }
    ask(&window, move |app, _| {
        assert!(!app.helm.active && app.tab == MainTab::Screens);
        assert_eq!(app.term_sync.attachment(), before, "a hidden terminal was attached");
    });
    assert!(helpers.try_recv().is_err(), "returning to Screens started the helper again");
    window.close();
}

fn open_tiles(host: &HostFixture) -> (WindowHandle<ArmadaApp>, UnixStream) {
    let window = window_of(vec![host.entry.clone()]);
    let listing = host.listing("office", "a", "Testing");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Testing"));
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Tiles(true)), cx));
    assert!(comes_to_show(&window, "Site · Office · a"));
    (window, listing)
}

#[test]
fn active_projects_only_hides_stopped_tiles_but_keeps_their_requests_in_needs_you() {
    use helm::{Message, Page};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let (window, mut watch) = open_tiles(&host);
    // Show both columns before using the filter, so scrolling cannot
    // account for a missing project.
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(1280.), px(800.))));
    let stopped = Project {
        tree: "archive".into(),
        name: "Archive".into(),
        stopped: 2,
        lead: Some(Lead { id: "archived".into(), handle: "archived".into(), state: State::Stopped, spawn: None, run: None, note: String::new() }),
        requests: vec![Need { at: 2, by: None, text: "Keep this copy?".into(), target: Target::Decision { id: "save".into() } }],
        ..Default::default()
    };
    send(&mut watch, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![stopped], removed: vec![] });
    assert!(comes_to_show(&window, "Archive · Office"));
    let toggle = || {
        let checkbox = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some("Active projects only")).unwrap();
        let at = point(px(checkbox.x + 6.), px(checkbox.y + checkbox.height / 2.));
        ask(&window, move |_, cx| cx.headless_click(at));
    };
    toggle();
    assert!(comes_to_show(&window, "All Hosts · 1 project"));
    assert!(comes_to_show(&window, "Site · Office · a"));
    assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Archive"))));
    ask(&window, |app, cx| app.message(Msg::Helm(Message::Page(Page::Needs)), cx));
    assert!(comes_to_show(&window, "Keep this copy?"));
    ask(&window, |app, cx| {
        app.message(Msg::Helm(Message::Page(Page::Overview)), cx);
        app.message(Msg::Helm(Message::Tiles(false)), cx);
    });
    assert!(comes_to_show(&window, "Projects (1)"));
    toggle();
    assert!(comes_to_show(&window, "Projects (2)"));
    assert!(comes_to_show(&window, "Archive"));
    window.close();
}

#[test]
fn helm_tiles_share_a_preview_only_while_a_window_shows_it() {
    use olo_armada_proto::helm_preview::{Frame, Reply, Request, Row};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), olo_armada_proto::helm_preview::WHOLE_VERSION);
    let (first, _a) = open_tiles(&host);
    let (mut lines, mut out) = host.previews.recv_timeout(WAIT).expect("a preview stream");
    let mut read = || serde_json::from_str::<Request>(&lines.next().expect("still connected").unwrap()).unwrap();
    let Request::Watch { watch, tiles } = read() else { panic!("missing watch") };
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0].run, 7);
    assert!(tiles[0].whole());
    let (second, _b) = open_tiles(&host);
    let table = |window: &WindowHandle<ArmadaApp>| ask(window, |app, cx| app.message(Msg::Helm(helm::Message::Tiles(false)), cx));
    table(&first);
    assert!(comes_to_show(&first, "Testing"));
    out.write_all(&Reply::Watching { watch }.encode().unwrap()).unwrap();
    let frame = Frame {
        watch,
        tile: 0,
        revision: 1,
        seq: 8,
        frame_base: None,
        source_cols: 1,
        source_rows: 1,
        top: 0,
        cols: 1,
        rows: 1,
        omitted_right: false,
        layout: None,
        changed: vec![Row { y: 0, runs: vec![] }],
    };
    out.write_all(&Reply::Frame(frame.clone()).encode().unwrap()).unwrap();
    assert!(matches!(read(), Request::Consumed { watch: w, revision: 1, applied: true, .. } if w == watch));
    // A patch against the wrong base must leave revision 1 intact. The
    // next patch can still update that screen without a blank in between.
    for (revision, base, expected) in [(2, 99, false), (3, 1, true)] {
        let patch = Frame { revision, frame_base: Some(base), seq: 8 + revision, ..frame.clone() };
        out.write_all(&Reply::Frame(patch).encode().unwrap()).unwrap();
        assert!(matches!(read(), Request::Consumed { watch: w, revision: r, applied, .. } if w == watch && r == revision && applied == expected));
    }
    out.write_all(&Reply::TooDense { watch, tile: 0 }.encode().unwrap()).unwrap();
    for (revision, base, expected) in [(4, Some(3), false), (5, None, true)] {
        let next = Frame { revision, frame_base: base, seq: 8 + revision, ..frame.clone() };
        out.write_all(&Reply::Frame(next).encode().unwrap()).unwrap();
        assert!(matches!(read(), Request::Consumed { watch: w, revision: r, applied, .. } if w == watch && r == revision && applied == expected));
    }
    ask(&second, |_, cx| cx.headless_suspended(true));
    assert!(matches!(read(), Request::Watch { watch: w, tiles } if w > watch && tiles.is_empty()));
    assert!(lines.next().is_none());
    assert!(host.previews.try_recv().is_err());
    ask(&second, |_, cx| cx.headless_suspended(false));
    let (mut resumed, _out) = host.previews.recv_timeout(WAIT).expect("preview after restore");
    let mut next = || serde_json::from_str::<Request>(&resumed.next().unwrap().unwrap()).unwrap();
    assert!(matches!(next(), Request::Watch { tiles, .. } if tiles.len() == 1));
    table(&second);
    assert!(matches!(next(), Request::Watch { tiles, .. } if tiles.is_empty()));
    first.close();
    second.close();
}

#[test]
fn reconnecting_after_an_upgrade_watches_the_second_terminal_too() {
    use olo_armada_proto::helm_preview::{Request, VERSION, WHOLE_VERSION};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("upgrade");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), WHOLE_VERSION);
    let (window, _listing) = open_tiles(&host);
    let (mut old, _writer) = host.previews.recv_timeout(WAIT).unwrap();
    let request = |line: std::io::Result<String>| serde_json::from_str::<Request>(&line.unwrap()).unwrap();
    assert!(matches!(request(old.next().unwrap()), Request::Watch { tiles, .. } if tiles.len() == 1));
    host.version.store(VERSION, std::sync::atomic::Ordering::Release);
    ask(&window, |app, cx| {
        let generation = app.connections.generation("Office").unwrap();
        app.message(Msg::HostLost("Office".into(), generation, String::new()), cx);
    });
    let _fresh = host.listing("upgraded", "a", "Running");
    let (mut new, _writer) = host.previews.recv_timeout(WAIT).unwrap();
    let Request::Terminals { terminals, .. } = request(new.next().unwrap()) else { panic!("still using the old watch") };
    assert_eq!(terminals.len(), 2);
    assert!(terminals.iter().any(|t| t.agent_id == "c" && t.pty_id == "pty-2"));
    assert!(host.previews.try_recv().is_err(), "the tile opened a second stream");
    window.close();
}

#[test]
fn helm_v1_keeps_a_partial_preview_live_on_one_connection() {
    use olo_armada_proto::helm_preview::{Frame, LEGACY, Reply, Request, Row};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), 1);
    let (window, _listing) = open_tiles(&host);
    let (mut lines, mut out) = host.previews.recv_timeout(WAIT).unwrap();
    let mut read = || serde_json::from_str::<Request>(&lines.next().unwrap().unwrap()).unwrap();
    let Request::Watch { watch, tiles } = read() else { panic!("missing watch") };
    assert_eq!((tiles[0].max_cols, tiles[0].max_rows), LEGACY);
    out.write_all(&Reply::Watching { watch }.encode().unwrap()).unwrap();
    for revision in 1..=2 {
        let frame = Frame {
            watch,
            tile: 0,
            revision,
            seq: revision,
            frame_base: None,
            source_cols: 100,
            source_rows: 30,
            top: 29,
            cols: 80,
            rows: 1,
            omitted_right: true,
            layout: None,
            changed: vec![Row { y: 0, runs: vec![] }],
        };
        out.write_all(&Reply::Frame(frame).encode().unwrap()).unwrap();
        assert!(matches!(read(), Request::Consumed { revision: r, applied: true, .. } if r == revision));
    }
    assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.value.as_deref().is_some_and(|v| v.contains("Cropped to 80 × 1") && v.contains("Update required"))));
    assert!(host.previews.try_recv().is_err());
    window.close();
}

#[test]
fn helm_tiles_on_a_summary_only_host_still_open_the_lead_and_restore_focus() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let (window, mut watch) = open_tiles(&host);
    let other = Project {
        tree: "z".into(),
        name: "Tools".into(),
        stopped: 1,
        lead: Some(Lead { id: "tools".into(), handle: "tools".into(), state: State::Stopped, spawn: None, run: None, note: String::new() }),
        ..Default::default()
    };
    send(&mut watch, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![other], removed: vec![] });
    assert!(comes_to_show(&window, "Leads: All (2)"));
    let tile = |name: &str| olo_kit::lint::nodes(&window).into_iter().find(|n| n.name.as_deref().is_some_and(|s| s.starts_with(name))).unwrap();
    let press = |key: &'static str| {
        ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
        ask(&window, |_, _| ());
    };
    let selected = |name: &str| {
        let until = std::time::Instant::now() + WAIT;
        loop {
            ask(&window, |_, _| ());
            if olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|s| s.starts_with(name)) && n.selected == Some(true) && n.focused) {
                break;
            }
            assert!(std::time::Instant::now() < until, "no keyboard focus on {name}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let site = "Site · Office · a";
    for _ in 0..32 {
        if tile(site).focused {
            break;
        }
        press("tab");
    }
    assert!(tile(site).focused);
    press("right");
    selected("Tools · Office");
    press("left");
    selected(site);
    let button = tile(site);
    let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
    ask(&window, move |_, cx| cx.headless_click(at));
    assert!(comes_to_show(&window, site));
    press("enter");
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(640.), px(400.))));
    ask(&window, |app, cx| app.message(Msg::Go(-1), cx));
    assert!(comes_to_show(&window, "Site · Office · a"));
    selected(site);
    let filter = |query: &'static str| {
        ask(&window, move |app, cx| {
            app.helm.search.update(cx, |field, cx| field.set_text(query.to_owned(), cx));
            app.message(Msg::Helm(helm::Message::Search), cx);
        });
        ask(&window, |_, _| ());
    };
    filter("no matching project");
    assert!(comes_to_show(&window, "Clear Filters"));
    assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Open")), "empty results still offered the previous project");
    filter("Tools");
    assert!(tile("Open Project").enabled);
    assert!(comes_to_show(&window, "Tools · Office"));
    assert!(host.previews.try_recv().is_err());
    window.close();
}

#[test]
fn leads_all_tracks_arrivals_until_a_project_is_unchecked() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let (window, mut listing) = open_tiles(&host);
    let key = |key: &str| {
        // Space without its character signals an unfinished IME composition.
        let keystroke = olo_kit::Keystroke::parse(key).unwrap().with_simulated_ime();
        ask(&window, move |_, cx| cx.headless_key_event(olo_kit::KeyDownEvent { keystroke, is_held: false })).recv_timeout(WAIT).unwrap();
        ask(&window, |_, _| ());
    };
    let open = || {
        let field = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.starts_with("Leads"))).unwrap();
        let at = point(px(field.x + 10.), px(field.y + field.height / 2.));
        ask(&window, move |_, cx| cx.headless_click(at));
        assert!(comes_to_show(&window, "Space toggles"));
    };
    let arrival = |cursor, tree: &str, id: &str| Project {
        tree: tree.into(),
        name: tree.into(),
        working: 1,
        lead: Some(Lead { id: id.into(), handle: id.into(), state: State::Working, run: Some("pty-1".into()), spawn: Some(cursor), note: String::new() }),
        ..Default::default()
    };
    open();
    key("space");
    assert!(comes_to_show(&window, "0 of 1 selected"));
    key("escape");
    assert!(comes_to_show(&window, "No leads selected"));
    send(&mut listing, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![arrival(1, "Tools", "b")], removed: vec![] });
    assert!(comes_to_show(&window, "Leads: 0 of 2"));
    open();
    let mark = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "CheckBox" && n.name.as_deref().is_some_and(|s| s.starts_with("Tools · Office"))).unwrap();
    let at = point(px(mark.x + mark.width / 2.), px(mark.y + mark.height / 2.));
    ask(&window, move |_, cx| cx.headless_click(at));
    assert!(comes_to_show(&window, "1 of 2 selected"));
    key("enter");
    assert!(comes_to_show(&window, "Tools · Office · b"));
    send(&mut listing, Frame { epoch: "office".into(), cursor: 2, host: None, projects: vec![arrival(2, "Tools", "new"), arrival(3, "Web", "c")], removed: vec![] });
    assert!(comes_to_show(&window, "Leads: 1 of 3"));
    assert!(comes_to_show(&window, "Tools · Office · new"));
    open();
    key("home");
    key("space");
    key("escape");
    send(&mut listing, Frame { epoch: "office".into(), cursor: 3, host: None, projects: vec![arrival(4, "Notes", "d")], removed: vec![] });
    assert!(comes_to_show(&window, "Leads: All (4)"));
    window.close();
}

#[test]
fn a_cold_pane_can_paint_while_input_waits_for_a_numbered_base() {
    use olo_armada_proto::helm_preview::{Appearance, Frame, Ink, Layout, Reply, Request, Row, Run, VERSION};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("late-picture");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), VERSION);
    let window = window_of(vec![host.entry.clone()]);
    let _listing = host.listing("first", "a", "Working");
    assert!(comes_saying(&window, "c", "Office", || ()));
    let (answer, held) = mpsc::channel();
    *host.attach.lock().unwrap() = Some(held);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, cx| {
        app.pty_tx = tx;
        app.unlocked_terminals.insert(app.agent_key("t", "c"));
        app.message(Msg::ShowAgent("c".into()), cx);
    });
    while host.private.recv_timeout(WAIT).unwrap() != "Attach" {}
    let (mut lines, mut out) = host.previews.recv_timeout(WAIT).unwrap();
    let mut read = || serde_json::from_str::<Request>(&lines.next().unwrap().unwrap()).unwrap();
    let Request::Terminals { watch, terminals } = read() else { panic!("no terminal watch") };
    let tile = terminals.iter().position(|t| t.pty_id == "pty-2").unwrap() as u16;
    while !matches!(read(), Request::Priority { visible, .. } if visible.contains(&tile)) {}
    out.write_all(&Reply::Watching { watch }.encode().unwrap()).unwrap();
    ask(&window, |app, cx| {
        app.terminal.update(cx, |t, cx| {
            t.redraw_time = Some(std::time::Instant::now());
            t.paste_text("held".into(), cx);
        });
    });
    let picture = |watch, revision, text: &str| Reply::Frame(Frame {
        watch, tile, revision, seq: 1, frame_base: None,
        source_cols: 80, source_rows: 1, top: 0, cols: 80, rows: 1, omitted_right: false,
        layout: Some(Layout { cursor: None, alternate: false, wrapped: vec![], appearance: Some(Appearance {
            own_colors: true, foreground: None, background: None, cursor: None, shape: 2, wide: false, blinking: false, password: false,
        }) }),
        changed: vec![Row { y: 0, runs: vec![Run { x: 0, width: text.len() as u16, text: text.into(), ink: Ink::default() }] }],
    }).encode().unwrap();
    out.write_all(&picture(watch - 1, 1, "stale")).unwrap();
    out.write_all(&picture(watch, 2, "pending")).unwrap();
    while !matches!(read(), Request::Consumed { revision: 2, applied: true, .. }) {}
    // Consumed releases the sender before the window paints. Check
    // input first so each frame has flushed before we read the painter.
    assert!(ask(&window, |app, _| app.term_sync.input_pty().is_none()));
    assert_eq!(ask(&window, |app, cx| app.terminal.read(cx).painted_line()), "pending");
    assert!(writer.try_recv().is_err());
    answer.send(ResponseData::PtyAttached { pty_id: "pty-2".into(), snapshot: b"Ready".to_vec(), cols: 80, rows: 24, seq: Some(2), ended: false }).unwrap();
    assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"held");
    out.write_all(&picture(watch, 3, "late")).unwrap();
    while !matches!(read(), Request::Consumed { revision: 3, .. }) {}
    assert!(ask(&window, |app, _| app.term_sync.attached_to("pty-2")));
    assert_eq!(ask(&window, |app, cx| app.terminal.read(cx).painted_line()), "Ready");
    window.close();
}

#[test]
fn reconnecting_to_the_same_pty_discards_the_old_connections_typing() {
    use olo_armada_proto::helm_preview::{Appearance, Frame, Layout, Row, VERSION};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("lost-attach");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), VERSION);
    let window = window_of(vec![host.entry.clone()]);
    let _listing = host.listing("first", "a", "Working");
    assert!(comes_saying(&window, "c", "Office", || ()));
    let block = || {
        let (answer, reply) = mpsc::channel();
        *host.attach.lock().unwrap() = Some(reply);
        answer
    };
    let attached = || while host.private.recv_timeout(WAIT).unwrap() != "Attach" {};
    let first = block();
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, cx| {
        app.pty_tx = tx;
        app.unlocked_terminals.insert(app.agent_key("t", "c"));
        app.message(Msg::ShowAgent("c".into()), cx);
    });
    attached();
    let second = block();
    ask(&window, |app, cx| {
        let picture = Arc::new(Frame {
            watch: 1,
            tile: 0,
            revision: 1,
            seq: 1,
            frame_base: None,
            source_cols: 80,
            source_rows: 1,
            top: 0,
            cols: 80,
            rows: 1,
            omitted_right: false,
            layout: Some(Layout {
                cursor: None,
                alternate: false,
                wrapped: vec![],
                appearance: Some(Appearance { own_colors: true, foreground: None, background: None, cursor: None, shape: 2, wide: false, blinking: false, password: false }),
            }),
            changed: vec![Row { y: 0, runs: vec![] }],
        });
        app.terminal.update(cx, |t, cx| {
            t.redraw_time = Some(std::time::Instant::now());
            t.begin_attach(Some("pty-2"), Some(&picture), cx);
            t.paste_text("old".into(), cx);
        });
        let generation = app.connections.generation("Office").unwrap();
        app.message(Msg::HostLost("Office".into(), generation, String::new()), cx);
    });
    first.send(ResponseData::Ok).unwrap();
    let _fresh = host.listing("second", "a", "Working");
    attached();
    second.send(ResponseData::PtyAttached { pty_id: "pty-2".into(), snapshot: b"Ready".to_vec(), cols: 80, rows: 24, seq: Some(2), ended: false }).unwrap();
    let until = std::time::Instant::now() + WAIT;
    while !ask(&window, |app, _| app.term_sync.numbered_pty() == Some("pty-2")) {
        assert!(std::time::Instant::now() < until);
    }
    ask(&window, |app, cx| app.terminal.update(cx, |t, cx| t.paste_text("new".into(), cx)));
    assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"new");
    window.close();
}

#[test]
fn helm_leaves_no_silent_local_requests_for_handover() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("handover");
    let first = HostFixture::new("Office", "a", &dir.join("one.sock"));
    let other = HostFixture::new("Studio", "c", &dir.join("two.sock"));
    let window = window_of(vec![first.entry.clone(), other.entry.clone()]);
    let _first = first.listing("first", "a", "First");
    let _other = other.listing("other", "c", "Second");
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(comes_to_show(&window, "Second"));
    // Accepted connections still waiting for a first request hold up handover.
    assert_eq!(other.silent.load(std::sync::atomic::Ordering::SeqCst), 0);
    window.close();
}

#[test]
fn opening_a_preloaded_project_keeps_the_removal_and_board_pushed_during_the_read() {
    use helm::{Key, Link, Message};
    let _lint = olo_kit::lint::Lint::new();
    for decision in [false, true] {
        let dir = crate::test_dir::TestDir::new("preload");
        let (release, hold) = mpsc::channel();
        let host = HostFixture::launch("Office", "a", &dir.join("office.sock"), 0, false, Some(hold));
        let window = window_of(vec![host.entry.clone()]);
        let mut listing = host.listing("office", "a", "Working");
        let target = Target::Decision { id: "new".into() };
        let row = Project {
            tree: "b".into(), name: "Second".into(), handles: vec!["lead".into()],
            lead: Some(Lead { id: "lead".into(), handle: "lead".into(), run: None, spawn: None, state: State::Working, note: "Testing".into() }),
            requests: vec![Need { at: 1, by: None, text: "Ship today?".into(), target: target.clone() }],
            ..Default::default()
        };
        send(&mut listing, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![row], removed: vec![] });
        while host.private.recv_timeout(WAIT).unwrap() != "Preload" {}
        ask(&window, |app, cx| {
            let generation = app.connections.generation("Office").unwrap();
            let entries = vec![BoardEntry {
                id: "new".into(), tree_id: "b".into(), section: BoardSection::DecisionsForOwner, text: "Ship today?".into(),
                owner: None, updated_by: "lead".into(), updated_at: 2, updated_by_person: None, updated_by_known: None,
            }];
            for push in [
                ServerPush::AgentRemoved { tree_id: "b".into(), agent_id: "gone".into(), handle: "gone".into() },
                ServerPush::BoardUpdated { tree_id: "b".into(), entries },
            ] {
                app.message(Msg::HostPush("Office".into(), generation, Box::new(push)), cx);
            }
            app.command("helm", cx);
        });
        release.send(()).unwrap();
        let end = std::time::Instant::now() + WAIT;
        while !ask(&window, |app, _| app.held_project("Office", "b").is_some() && app.connections.helm("Office").unwrap().0.projects.iter().any(|p| p.tree == "b")) {
            assert!(std::time::Instant::now() < end);
        }
        let first = ask(&window, move |app, cx| {
            let link = if decision { Link::Request(target) } else { Link::Project(Some("lead".into())) };
            app.message(Msg::Helm(Message::Open(Key { host: "Office".into(), tree: "b".into(), link })), cx);
            (app.active_tree.clone(), app.agents.iter().any(|a| a.handle == "gone"), app.board.first().map(|e| e.id.clone()))
        });
        assert_eq!(first, (Some("b".into()), false, Some("new".into())));
        window.close();
    }
}

#[test]
fn an_unrelated_board_update_leaves_a_full_terminal_watch_alone() {
    use olo_armada_proto::helm_preview::{MAX_TILES, VERSION};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("quiet-watch");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), VERSION);
    let window = window_of(vec![host.entry.clone()]);
    let _listing = host.listing("office", "a", "Working");
    let _stream = host.previews.recv_timeout(WAIT).unwrap();
    let (before, after) = ask(&window, |app, cx| {
        let generation = app.connections.generation("Office").unwrap();
        let mut push = |app: &mut ArmadaApp, event| app.message(Msg::HostPush("Office".into(), generation, Box::new(event)), cx);
        for n in 0..MAX_TILES {
            let mut a = working(&format!("agent{n}"), "Working", 2);
            a.pty_id = Some(format!("run{n}"));
            push(app, ServerPush::AgentUpdated(a));
        }
        let before = app.connections.watch_counts("Office");
        push(app, ServerPush::BoardUpdated { tree_id: "t".into(), entries: vec![] });
        let mut a = working("agent5", "Waiting", 3);
        a.pty_id = Some("run5".into());
        a.state = AgentState::Idle;
        push(app, ServerPush::AgentUpdated(a));
        (before, app.connections.watch_counts("Office"))
    });
    assert!(before.0 > 0 && before.1 > 0);
    assert_eq!(before, after, "rebuilt terminal lists or published another watch");
    window.close();
}

#[test]
fn a_full_watch_keeps_the_same_siblings_after_a_push_and_a_refresh() {
    use olo_armada_proto::helm_preview::{MAX_TILES, Request, VERSION};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("sibling-watch");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), VERSION);
    let window = window_of(vec![host.entry.clone()]);
    let _listing = host.listing("office", "a", "Working");
    let (mut lines, socket) = host.previews.recv_timeout(WAIT).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let mut full_watch = || loop {
        if let Request::Terminals { terminals, .. } = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
            && terminals.len() == MAX_TILES
        {
            break terminals.into_iter().map(|t| t.agent_id).collect::<Vec<_>>();
        }
    };
    let sibling = |handle: &str| {
        let mut a = working(handle, "Working", 3);
        a.pty_id = Some(format!("run-{handle}"));
        a
    };
    let workers: Vec<_> = (1..=MAX_TILES).map(|n| format!("w{n}")).collect();
    let mut agents: Vec<_> = workers.iter().map(|h| sibling(h)).collect();
    agents.reverse();
    let listing = |agents| FullSnapshot { active_tree: Some("t".into()), agents, project_only: true, ..Default::default() };
    ask(&window, move |app, cx| {
        app.command("helm", cx);
        app.apply_snapshot(listing(agents), false, cx);
    });
    assert_eq!(full_watch(), workers);
    ask(&window, move |app, cx| {
        let generation = app.connections.generation("Office").unwrap();
        app.message(Msg::HostPush("Office".into(), generation, Box::new(ServerPush::AgentUpdated(sibling("a")))), cx);
    });
    let from_push = full_watch();
    let mut want = workers.clone();
    want.insert(0, "a".into());
    want.truncate(MAX_TILES);
    assert_eq!(from_push, want);
    let mut refreshed: Vec<_> = workers.iter().map(|h| sibling(h)).collect();
    refreshed.push(sibling("a"));
    refreshed.sort_by(|a, b| a.handle.cmp(&b.handle));
    let (before, after) = ask(&window, move |app, cx| {
        let before = app.connections.watch_counts("Office");
        app.apply_snapshot(listing(refreshed), false, cx);
        (before, app.connections.watch_counts("Office"))
    });
    assert_eq!(before, after, "the refresh replaced a current watch");

    // A bad parent link must not cost the first two agents their previews.
    // Keep enough other terminals to fill the watch even if both are lost.
    let mut listed: Vec<_> = (1..=MAX_TILES + 2).map(|n| sibling(&format!("w{n}"))).collect();
    listed[0].parent_handle = Some("w2".into());
    listed[1].parent_handle = Some("w1".into());
    listed.reverse();
    ask(&window, move |app, cx| app.apply_snapshot(listing(listed), false, cx));
    assert_eq!(full_watch(), workers);
    window.close();
}

/// Going from Helm to a project keeps Show Stopped as the person set it, and keeps the
/// sidebar's search words when it goes back to the project they were typed in; another
/// project starts with none. A stopped lead gone to with Show Stopped off, its handle
/// matching the search, is listed as the agent chosen. The project's folds stay too, also
/// after another project was shown, and going to an agent inside a folded branch opens that
/// branch. (Every jump from Helm turned Show Stopped on and cleared the words; every one,
/// and every project picked in the project menu, opened all the project's folds.)
#[test]
fn going_from_helm_keeps_show_stopped_the_projects_folds_and_its_own_search_words() {
    use helm::{Key, Link, Message};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm-keeps");
    // (Second's pins answered at once: its read isn't held.)
    let (release, hold) = mpsc::channel();
    release.send(()).unwrap();
    let host = HostFixture::launch("Office", "a", &dir.join("office.sock"), 0, false, Some(hold));
    let window = window_of(vec![host.entry.clone()]);
    let mut listing = host.listing("office", "a", "Working");
    let second = Project {
        tree: "b".into(),
        name: "Second".into(),
        handles: vec!["lead".into()],
        lead: Some(Lead { id: "lead".into(), handle: "lead".into(), run: None, spawn: None, state: State::Working, note: "Testing".into() }),
        ..Default::default()
    };
    send(&mut listing, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![second], removed: vec![] });
    assert!(comes_saying(&window, "a", "Office", || ()));
    ask(&window, |app, cx| {
        app.message(Msg::SidebarFiltered("a".into()), cx);
        app.message(Msg::SidebarShowStopped(false), cx);
    });
    // (Helm, then Open Project on `tree`'s row, its lead `lead`; once the visit is done,
    // the project shown, the search words and Show Stopped.)
    let go = |tree: &'static str, link: Link| {
        ask(&window, move |app, cx| {
            app.command("helm", cx);
            app.message(Msg::Helm(Message::Open(Key { host: "Office".into(), tree: tree.into(), link })), cx);
        });
        let until = std::time::Instant::now() + WAIT;
        loop {
            let (busy, now) = ask(&window, |app, _| (app.helm.active || app.navigation.waiting_for_test(), (app.active_tree.clone(), app.sidebar_query.clone(), app.sidebar_show_stopped)));
            if !busy && now.0.as_deref() == Some(tree) {
                return now;
            }
            assert!(std::time::Instant::now() < until, "the jump never came to {tree}: {now:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let open = |tree: &'static str, lead: &'static str| go(tree, Link::Project(Some(lead.into())));
    let at = |tree: &str, words: &str| (Some(tree.to_owned()), words.to_owned(), false);
    assert_eq!(open("t", "a"), at("t", "a"), "Open Project, back to the project the words were typed in");
    ask(&window, |app, cx| {
        let mut a = working("a", "Office", 3);
        a.state = AgentState::Stopped;
        app.message(Msg::Push(Box::new(ServerPush::AgentUpdated(a))), cx);
    });
    assert_eq!(open("t", "a"), at("t", "a"), "Open Project, its lead stopped");
    ask(&window, |_, _| ());
    let listed = ask(&window, |app, _| (app.selected_agent.clone(), app.side_rows.iter().any(|r| r.key.as_agent() == Some("a"))));
    assert_eq!(listed, (Some("a".into()), true), "the stopped lead gone to, chosen and listed");
    assert_eq!(open("b", "lead"), at("b", ""), "Open Project, another project");

    // (The project's c under its lead, cut off, and the lead's branch folded.)
    let mut c = working("c", "Office", 2);
    (c.parent_handle, c.cut_off) = (Some("a".into()), Some("The connection was lost.".into()));
    let cut_off = Target::Agent { id: "c".into(), run: c.pty_id.clone(), reason: olo_armada_proto::helm::Reason::CutOff };
    *host.agents.lock().unwrap() = Some(vec![working("a", "Office", 2), c]);
    // (Waited for: a project shown again may show its last listing first, then this one.)
    let rows_come = |want: &[&str], what: &str| {
        let until = std::time::Instant::now() + WAIT;
        loop {
            let (under, rows) = ask(&window, |app, _| {
                let under = app.agents.iter().any(|a| a.handle == "c" && a.parent_handle.is_some());
                (under, app.side_rows.iter().filter_map(|r| r.key.as_agent().map(str::to_owned)).collect::<Vec<_>>())
            });
            if under && rows == want {
                return;
            }
            assert!(std::time::Instant::now() < until, "{what}: {rows:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    open("t", "a");
    rows_come(&["a", "c"], "c under its lead");
    ask(&window, |app, cx| app.message(Msg::ToggleFold(crate::sidebar_filter::RowKey::Agent("a".into()), false), cx));
    rows_come(&["a"], "the lead's branch folded");
    open("b", "lead");
    open("t", "a");
    rows_come(&["a"], "the folds of the project gone back to");
    // (Helm goes to a request while the project's row lists it.)
    let asking = Project {
        tree: "t".into(),
        name: "Site".into(),
        handles: vec!["a".into(), "c".into()],
        lead: Some(Lead { id: "a".into(), handle: "a".into(), run: None, spawn: None, state: State::Working, note: "Testing".into() }),
        requests: vec![Need { at: 1, by: None, text: "The connection was lost.".into(), target: cut_off.clone() }],
        ..Default::default()
    };
    send(&mut listing, Frame { epoch: "office".into(), cursor: 2, host: None, projects: vec![asking], removed: vec![] });
    let until = std::time::Instant::now() + WAIT;
    while !ask(&window, |app, _| app.connections.helm("Office").is_some_and(|(book, _)| book.projects.iter().any(|p| p.tree == "t" && p.requests.iter().any(|r| matches!(r.target, Target::Agent { .. }))))) {
        assert!(std::time::Instant::now() < until, "Helm never listed the request");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    go("t", Link::Request(cut_off));
    rows_come(&["a", "c"], "the branch over the agent gone to");
    window.close();
}

/// A project's accent colour in the Helm: its tile and its row in the Projects table read
/// it beside its name, and the first colour moves the tiles 4 points down, the strip over
/// each coloured one drawn in that room; a window too short for the strip draws none and
/// moves nothing. (Faults it would catch: a chip agents can't read, tiles moved where no
/// tile has a colour or where no strip is drawn, and a strip drawn over a tile's head.)
#[test]
fn the_helm_reads_a_projects_accent_colour_and_makes_room_for_its_strip() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("helm");
    let host = HostFixture::new("Office", "a", &dir.join("office.sock"));
    let (window, mut watch) = open_tiles(&host);
    let teal = olo_kit::tr!("{}, {}", "Site", olo_kit::words::tr("Teal"));
    let told = |watch: &mut UnixStream, cursor: u64, accent: Option<&str>| {
        let project = Project {
            tree: "t".into(),
            name: "Site".into(),
            accent: accent.map(str::to_owned),
            working: 1,
            handles: vec!["a".into()],
            lead: Some(Lead { id: "a".into(), handle: "a".into(), run: Some("pty-1".into()), spawn: Some(7), state: State::Working, note: "Testing".into() }),
            requests: vec![Need { at: 1, by: None, text: "Keep the old build?".into(), target: Target::Pin { name: "release".into(), created: 1 } }],
            ..Default::default()
        };
        send(watch, Frame { epoch: "office".into(), cursor, host: None, projects: vec![project], removed: vec![] });
    };
    // (Where the tile is in a window `h` tall with its name read so: once the window has its
    // size and has drawn the Helm's news of the tile. Asked only where the size changes: a
    // window asked for the size it has hears nothing back, and its resize stays pending.)
    let top = |h: f32, coloured: bool| {
        ask(&window, move |_, cx| {
            let now = cx.viewport_size();
            if (f32::from(now.width) - 1060.0).abs() >= 0.5 || (f32::from(now.height) - h).abs() >= 0.5 {
                cx.resize_window(olo_kit::size(px(1060.0), px(h)));
            }
        });
        olo_kit::lint::settle(&window);
        let teal = teal.clone();
        let tile = move |nodes: &[olo_kit_base::commands::UiNode]| {
            nodes.iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.starts_with("Site") && s.starts_with(teal.as_str()) == coloured)).map(|n| n.y)
        };
        crate::projects::test_host::drawn_until(&window, tile).unwrap_or_else(|| panic!("{h} tall: Site's tile isn't read as meant"))
    };
    let plain = top(680.0, false);
    told(&mut watch, 1, Some("teal"));
    assert_eq!(top(680.0, true), plain + crate::accent::STRIP, "the tiles aren't moved for the strip");
    // The Projects table reads it on the project's row.
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Tiles(false)), cx));
    let row = teal.clone();
    let read = crate::projects::test_host::drawn_until(&window, move |nodes| nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with(row.as_str()))).then_some(()));
    assert!(read.is_some(), "the Projects table doesn't read the colour");
    ask(&window, |app, cx| app.message(Msg::Helm(helm::Message::Tiles(true)), cx));
    // Too short for the strip: the tiles stay where they are with no colour.
    let short = top(260.0, true);
    told(&mut watch, 2, None);
    assert_eq!(top(260.0, false), short, "a short window moved its tiles for a strip it doesn't draw");
    window.close();
}

/// A tile's terminal is in the colours the person chose for their terminals, as the project
/// view's is: its ground, its default and ANSI letters, its ANSI grounds and its cursor,
/// whatever palette the host drew them with. They follow a change at once, with no new
/// picture from the host, and so does a tile still waiting for its first one. A tile with
/// words keeps the window's colours. What a program set of its own is shown as it set it. An
/// older host doesn't say which colours the program set. Where it gives text a palette index
/// and a ground, the text keeps the colour it sent, since the viewer's colour for that index
/// could be the same as the ground.
/// (Issue 219: under Always Dark on a light desktop the dark scheme's pale letters were on
/// a white ground.)
#[test]
fn helm_tiles_are_in_the_terminal_colours_the_person_chose() {
    use olo_armada_proto::helm_preview::{Ink, Request, VERSION};
    use olo_kit::metrics as m;
    use olo_kit_base::layout_review::{Fill, Parts, pos2};
    use olo_rex_term::{settings::SchemeChoice, terminal_pane::Metrics, themes};
    use olo_rex_vt::Rgb;
    use serde_json::json;

    struct Desktop;
    impl Drop for Desktop {
        fn drop(&mut self) {
            theme::set_standalone_mode(ThemeMode::Light);
        }
    }

    let _lint = olo_kit::lint::Lint::new();
    let _desktop = Desktop;
    theme::set_standalone_mode(ThemeMode::Light);
    let dir = crate::test_dir::TestDir::new("tile-colours");
    let host = HostFixture::serving("Office", "a", &dir.join("office.sock"), VERSION);
    let (window, mut listing) = open_tiles(&host);
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(1280.), px(800.))));
    let stopped = Project {
        tree: "archive".into(),
        name: "Archive".into(),
        stopped: 1,
        lead: Some(Lead { id: "archived".into(), handle: "archived".into(), state: State::Stopped, spawn: None, run: None, note: String::new() }),
        ..Default::default()
    };
    send(&mut listing, Frame { epoch: "office".into(), cursor: 1, host: None, projects: vec![stopped], removed: vec![] });
    assert!(comes_to_show(&window, "Archive · Office"));

    // What the tile named `name` fills at a cell of its terminal: the ground there, and the
    // colour of a line drawn in the cell.
    type Drawn = (Option<[f32; 4]>, Option<[f32; 4]>);
    let cells = |fills: Vec<Fill>, name: &'static str, cells: &'static [(f32, f32)]| -> Vec<Drawn> {
        olo_kit::lint::drawn(&window, move |cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            let tile = nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.starts_with(name))).unwrap();
            let size = olo_rex_term::settings::TermLook::default().font_size - 2.;
            let (cw, ch) = Metrics::new(cx.scale_factor(), None, size.max(10.), 1., 0.).cell;
            let head = m::CONTROL_HEIGHT + 2. * m::TIGHT;
            cells
                .iter()
                .map(|&(x, y)| {
                    let at = pos2(tile.x + 2. * m::TIGHT + (x + 0.5) * cw, tile.y + head + m::TIGHT + (y + 0.5) * ch);
                    let ground = fills.iter().rev().find(|f| f.rect.height() > 2. && f.rect.contains(at)).map(|f| f.color);
                    let line = fills.iter().rev().find(|f| {
                        f.rect.height() <= 2. && f.rect.left() <= at.x && at.x <= f.rect.right() && (f.rect.top() - at.y).abs() < ch / 2.
                    });
                    (ground, line.map(|f| f.color))
                })
                .collect()
        })
    };
    let fills = || olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills);
    let ink = |c: Rgb| {
        let c = themes::hsla(c);
        Some([c.h, c.s, c.l, c.a])
    };
    let named = olo_theme::looks::terminals(olo_theme::looks::DEFAULT, ThemeMode::Dark).into_iter().last().unwrap().id;
    let steps = [
        ("Always Dark", Some(TerminalLook::Scheme(SchemeChoice::Dark)), ThemeMode::Light),
        ("a named scheme", Some(TerminalLook::Colors(Some(named))), ThemeMode::Light),
        ("the look's own again", Some(TerminalLook::Colors(None)), ThemeMode::Light),
        ("Always Light", Some(TerminalLook::Scheme(SchemeChoice::Light)), ThemeMode::Dark),
        ("Follow the Look", Some(TerminalLook::Scheme(SchemeChoice::Auto)), ThemeMode::Dark),
        ("the desktop turned light", None, ThemeMode::Light),
    ];
    // The scheme after a step, and what the window filled in it. Where the desktop alone
    // turned, that is what the window drew by itself: nothing here asks it to draw again
    // (`drawn_fills` does).
    let turned = |change: &Option<TerminalLook>, mode| {
        let filled = if let Some(change) = change.clone() {
            theme::set_standalone_mode(mode);
            ask(&window, move |app, cx| app.message(Msg::TerminalLook(change), cx));
            fills()
        } else {
            window.with(|cx| drop(cx.set_paint_ext(Some(Box::new(Parts::default())))));
            theme::set_standalone_mode(mode);
            olo_kit::lint::drawn(&window, |cx| cx.set_paint_ext(None).and_then(|p| p.downcast::<Parts>().ok()).map(|p| p.fills)).unwrap()
        };
        let look = ask(&window, |app, _| app.config.terminal.clone());
        (themes::resolve_theme(&look, &theme::palette()), filled)
    };
    let mut wrong = Vec::new();
    let mut check = |step: &str, what: &str, got: Option<[f32; 4]>, want: Option<[f32; 4]>| {
        if got != want {
            wrong.push(format!("{step}: {what} is {got:?}, not {want:?}"));
        }
    };

    for (step, change, mode) in &steps {
        let (theme, filled) = turned(change, *mode);
        check(step, "a waiting tile's ground", cells(filled.clone(), "Site", &[(20., 8.)])[0].0, ink(theme.background));
        let [r, g, b, _] = theme::palette().document_background;
        check(step, "a stopped tile's ground", cells(filled, "Archive", &[(1., 1.)])[0].0, ink(Rgb::new(r, g, b)));
    }

    // Each letter is struck through, so its colour is a line's. The host's own palette is
    // none of the schemes'. Row 4 is as a host from before backgrounds had their index sends
    // it, row 3 a colour the program chose itself.
    let (mut lines, mut out) = host.previews.recv_timeout(WAIT).unwrap();
    let (watch, tile) = loop {
        if let Request::Terminals { watch, terminals } = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
            && terminals.len() == 2
        {
            break (watch, terminals.iter().position(|t| t.pty_id == "pty-1").unwrap());
        }
    };
    writeln!(out, "{}", json!({ "Watching": { "watch": watch } })).unwrap();
    const STRUCK: u8 = Ink::STRIKE;
    let run = |y: u16, ink: serde_json::Value| json!({ "y": y, "runs": [{ "x": 0, "width": 4, "text": "text", "ink": ink }] });
    let rows = json!([
        run(0, json!({ "fg": [1, 2, 3], "bg": null, "marks": STRUCK, "palette": 2 })),
        run(1, json!({ "fg": null, "bg": [4, 5, 6], "marks": 0, "bg_palette": 4 })),
        run(2, json!({ "fg": null, "bg": null, "marks": Ink::FAINT | Ink::INVERSE })),
        run(3, json!({ "fg": null, "bg": [10, 200, 30], "marks": 0 })),
        run(4, json!({ "fg": null, "bg": [200, 120, 10], "marks": 0 })),
        run(5, json!({ "fg": null, "bg": null, "marks": STRUCK })),
        { "y": 6, "runs": [] },
    ]);
    let mut show = |revision: u64, alternate: bool, rows: &serde_json::Value, appearance: serde_json::Value| {
        let frame = json!({ "Frame": {
            "watch": watch, "tile": tile, "revision": revision, "frame_base": null, "seq": revision, "source_cols": 40, "source_rows": 7,
            "top": 0, "cols": 40, "rows": 7, "omitted_right": false, "changed": rows,
            "layout": { "wrapped": [], "cursor": [1, 6], "alternate": alternate, "appearance": appearance },
        } });
        writeln!(out, "{frame}").unwrap();
        // (An alternate screen's tile reads as a fixed grid: the frame is in.)
        let fixed = crate::projects::test_host::drawn_until(&window, move |nodes| {
            let value = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.starts_with("Site")))?.value.clone()?;
            (value.contains(olo_kit::words::tr("Fixed grid")) == alternate).then_some(())
        });
        assert!(fixed.is_some(), "the picture never came to the tile");
    };
    show(1, true, &rows, json!({ "own_colors": true, "cursor": null, "shape": 2, "wide": false, "blinking": false, "password": false }));
    const CELLS: &[(f32, f32)] = &[(30., 5.), (0., 0.), (0., 1.), (0., 2.), (0., 3.), (0., 4.), (0., 5.), (1., 6.)];
    let mut themes_shown = Vec::new();
    for (step, change, mode) in &steps {
        let (theme, filled) = turned(change, *mode);
        let at = cells(filled, "Site", CELLS);
        check(step, "the ground", at[0].0, ink(theme.background));
        check(step, "green text", at[1].1, ink(themes::legible(theme.palette[2], theme.background, 4.5)));
        check(step, "a blue ground", at[2].0, ink(theme.palette[4]));
        check(step, "faint inverse text's ground", at[3].0, ink(themes::mix(theme.foreground, theme.background, 0.55)));
        check(step, "a ground the program chose", at[4].0, ink(Rgb::new(10, 200, 30)));
        check(step, "a ground from an older host", at[5].0, ink(Rgb::new(200, 120, 10)));
        check(step, "default text", at[6].1, ink(theme.foreground));
        check(step, "the cursor", at[7].1, ink(theme.cursor.unwrap()));
        themes_shown.push(theme);
    }
    // The program sets its default colours and its cursor's, on a light desktop, to those the
    // host has from a client in the dark scheme.
    let (dark, light) = (&themes_shown[0], themes_shown.last().unwrap());
    let own = [dark.foreground, dark.background, dark.cursor.unwrap()];
    let wire = |c: Rgb| [c.r, c.g, c.b];
    let [letters, ground, cursor] = own.map(wire);
    show(2, false, &rows, json!({ "own_colors": true, "foreground": letters, "background": ground, "cursor": cursor, "shape": 2, "wide": false, "blinking": false, "password": false }));
    let at = cells(fills(), "Site", CELLS);
    let [letters, ground, cursor] = own.map(ink);
    check("a program's own", "the ground", at[0].0, ground);
    check("a program's own", "default text", at[6].1, letters);
    check("a program's own", "the cursor", at[7].1, cursor);
    // An older host gives text its palette index even where the program changed that entry, and
    // sends the last client's cursor colour. Here the program changed entry 2, the text is on a
    // ground equal to the light scheme's entry 2, and the cursor has the light scheme's ground.
    let green = light.palette[2];
    let older = json!([
        run(0, json!({ "fg": [255, 255, 255], "bg": wire(green), "marks": STRUCK, "palette": 2 })),
        run(1, json!({ "fg": [255, 255, 255], "bg": null, "marks": STRUCK, "palette": 2 })),
        { "y": 2, "runs": [] }, { "y": 3, "runs": [] }, { "y": 4, "runs": [] }, { "y": 5, "runs": [] }, { "y": 6, "runs": [] },
    ]);
    show(3, true, &older, json!({ "cursor": wire(light.background), "shape": 2, "wide": false, "blinking": false, "password": false }));
    let at = cells(fills(), "Site", CELLS);
    check("an older host", "a ground", at[1].0, ink(green));
    check("an older host", "text on it", at[1].1, ink(themes::legible(Rgb::new(255, 255, 255), green, 4.5)));
    check("an older host", "text on the default ground", at[2].1, ink(themes::legible(green, light.background, 4.5)));
    check("an older host", "the cursor", at[7].1, ink(light.cursor.unwrap()));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    window.close();
}
