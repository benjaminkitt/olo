//! A project's accent colour in the window: its chip in the location field and the field's
//! menu, the strip under the menu bar, and Project ▸ Accent Colour.
use super::*;
use crate::projects::test_host::{COMES_GUARD, calls_of, drawn_until, watched};
use olo_kit::menu::MenuItem;
use olo_kit::words::tr;
use std::sync::mpsc;

/// What a host of projects `trees` answers `request` with, its daemon one that keeps accent
/// colours or one from before them (`keeps`): a colour asked is kept, and answered with its
/// projects.
fn painted_answer(trees: &Mutex<Vec<TreeSummary>>, keeps: bool, request: &Request) -> crate::projects::test_host::Answer {
    let status = painted_status(keeps);
    let profile = UserProfile { handle: "zoe".into(), ..Default::default() };
    Ok(match request {
        Request::Hello { .. } => ResponseData::Hello { status, profile, trees: trees.lock().unwrap().clone(), presence: Vec::new(), queued_notifications: Vec::new() },
        Request::DaemonStatus => ResponseData::DaemonStatus(status),
        Request::ProfileGet { .. } => ResponseData::Profile(profile),
        Request::TreeList => ResponseData::Trees(trees.lock().unwrap().clone()),
        // (Asked for Activity by the window, of a host that has none. An Ok is no answer to it:
        // the window says so, over whatever a test waits to see.)
        Request::DeliveryList { .. } => ResponseData::Deliveries(Vec::new()),
        Request::ProjectEdit { tree_id, accent: Some(colour), .. } => {
            let mut trees = trees.lock().unwrap();
            for tree in trees.iter_mut().filter(|t| t.tree_id == *tree_id) {
                tree.accent = (colour != "none").then(|| colour.clone());
            }
            ResponseData::Project { tree_id: tree_id.clone(), trees: trees.clone() }
        }
        _ => ResponseData::Ok,
    })
}

/// The status of a daemon that makes projects and keeps accent colours, or, with `keeps`
/// false, of one from before accent colours.
fn painted_status(keeps: bool) -> DaemonStatus {
    let mut status = status(true);
    status.project_accents = keeps;
    status
}

/// That host, on `sock`, refusing pink as a busy store would: what it was asked, as it answers.
fn painted_host(sock: &std::path::Path, trees: Arc<Mutex<Vec<TreeSummary>>>, keeps: bool) -> mpsc::Receiver<Request> {
    serve(sock, move |request| match request {
        Request::ProjectEdit { accent: Some(colour), .. } if colour == "pink" => Err(busy()),
        _ => painted_answer(&trees, keeps, request),
    })
}

fn busy() -> (String, String) {
    ("busy".into(), "the store is busy".into())
}

/// A host that keeps colours and holds back its answers to them until the test gives them.
/// Each colour asked reaches the test as the host hears it, with an answer of its own, so
/// the test keeps or refuses each one, as a busy store would, in any order.
struct Held {
    heard: mpsc::Receiver<Asked>,
}

/// A colour asked of a [`Held`] host: the project and the colour, its answer, and whether
/// another colour still waited for the test's answer when this one was asked (`beside`).
struct Asked {
    edit: (String, Option<String>),
    beside: bool,
    answer: mpsc::Sender<bool>,
    waiting: Arc<std::sync::atomic::AtomicUsize>,
}

impl Asked {
    /// Gives the host's answer: the colour kept, or refused as a busy store would refuse it.
    fn answer(self, kept: bool) {
        self.waiting.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.answer.send(kept).expect("the host stopped waiting for its answer");
    }
}

fn held_host(sock: &std::path::Path, trees: Arc<Mutex<Vec<TreeSummary>>>) -> Held {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (tell, heard) = mpsc::channel();
    let tell = Mutex::new(tell);
    let waiting = Arc::new(AtomicUsize::new(0));
    let _ = serve(sock, move |request| {
        let Request::ProjectEdit { tree_id, accent: Some(colour), .. } = request else { return painted_answer(&trees, true, request) };
        let beside = waiting.fetch_add(1, Ordering::SeqCst) > 0;
        let (answer, answered) = mpsc::channel();
        let _ = tell.lock().unwrap().send(Asked { edit: (tree_id.clone(), Some(colour.clone())), beside, answer, waiting: waiting.clone() });
        if answered.recv_timeout(COMES_GUARD).expect("the test never answered a colour") { painted_answer(&trees, true, request) } else { Err(busy()) }
    });
    Held { heard }
}

impl Held {
    /// Waits, under the hang guard, for the next colour the host is asked.
    fn next(&self) -> Asked {
        self.heard.recv_timeout(COMES_GUARD).expect("no colour asked in time")
    }

    /// Waits for the next colour the host is asked, and checks that it is `colour` for
    /// project `project`, asked while no other colour waited for an answer. It fails with
    /// `why` when another colour comes, or none comes before the hang guard.
    #[track_caller]
    fn asked(&self, project: &str, colour: &str, why: &str) -> Asked {
        let asked = self.heard.recv_timeout(COMES_GUARD).unwrap_or_else(|_| panic!("{why}: no colour was asked in time"));
        assert_eq!(asked.edit, edit_of(project, colour), "{why}");
        assert!(!asked.beside, "{colour} was asked of the host while another colour waited for its answer");
        asked
    }
}

/// Has the window choose `colours` while a [`Held`] host holds back its answer to a colour,
/// and checks that the turn asked the host for none of them, failing with `why` if it did:
/// each must wait for that answer. (A colour asked holds the turn's watch until the window
/// takes its answer, which the host is holding back. When the watch is free as soon as the
/// turn ends, the turn asked for nothing.)
#[track_caller]
fn chosen_behind(window: &WindowHandle<ArmadaApp>, colours: &'static [&'static str], why: &str) {
    let (taken, calls) = watched(window, move |app, cx| colours.iter().all(|c| app.command(&format!("project.accent.{c}"), cx)));
    assert!(taken, "{colours:?} weren't all taken");
    assert_eq!(calls.try_recv(), Err(mpsc::TryRecvError::Disconnected), "{why}");
}

fn painted(id: &str, name: &str, accent: Option<&str>) -> TreeSummary {
    TreeSummary { accent: accent.map(str::to_owned), ..project(id, name, 0) }
}

fn edit_of(project: &str, colour: &str) -> (String, Option<String>) {
    (project.to_owned(), Some(colour.to_owned()))
}

/// What agents read of the colour in `nodes`: the location field's value, and the strip's
/// (none where no strip is drawn).
fn said(nodes: &[olo_kit_base::commands::UiNode]) -> (String, Option<String>) {
    let field = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Switch project"))).and_then(|n| n.value.clone()).unwrap_or_default();
    (field, strip(nodes).map(|n| n.value.unwrap_or_default()))
}

/// What agents read of the colour in the window, once it has drawn what it holds.
fn read(window: &WindowHandle<ArmadaApp>) -> (String, Option<String>) {
    olo_kit::lint::drawn(window, |cx| said(&olo_kit::agent::tree(cx).nodes))
}

/// The strip's node in what is drawn, as agents find it.
fn strip(nodes: &[olo_kit_base::commands::UiNode]) -> Option<olo_kit_base::commands::UiNode> {
    let name = olo_kit::words::label_name(tr("Accent colour:"));
    nodes.iter().find(|n| n.role == "Status" && n.name.as_deref() == Some(name)).cloned()
}

/// Whether the window comes to read `field` and `strip`, before the hang guard.
fn comes_to_read(window: &WindowHandle<ArmadaApp>, field: &str, strip: Option<&str>) -> bool {
    let wanted = (field.to_owned(), strip.map(str::to_owned));
    drawn_until(window, move |nodes| (said(nodes) == wanted).then_some(())).is_some()
}

/// Project ▸ Accent Colour in `menus`: each row's command, whether it is checked and
/// whether it can be chosen; and the submenu's detail.
fn accent_rows(menus: &[olo_kit::Menu]) -> (Vec<(String, bool, bool)>, Option<String>) {
    let colours = menus
        .iter()
        .flat_map(|m| m.items.iter())
        .find_map(|item| match item {
            MenuItem::Submenu(m) if m.title.as_ref() == tr("Accent Colour") => Some(m.clone()),
            _ => None,
        })
        .expect("Project has no Accent Colour");
    let rows = colours.items.iter().filter_map(|item| if let MenuItem::Action(a) = item { Some((a.command.to_string(), a.checked, a.enabled)) } else { None }).collect();
    (rows, colours.detail.map(|d| d.to_string()))
}

/// Project ▸ Accent Colour as the menu bar has it.
fn accent_menu(window: &WindowHandle<ArmadaApp>) -> (Vec<(String, bool, bool)>, Option<String>) {
    ask(window, |app, cx| accent_rows(&app.menus(cx)))
}

/// The colours asked of the host since the test last read `asked`: each project's id and
/// its colour, with a note for a request that asked for more than a colour. (The host
/// records a colour before its answer leaves, so every colour answered is in the list.)
fn edits(asked: &mpsc::Receiver<Request>) -> Vec<(String, Option<String>)> {
    asked.try_iter().filter_map(edit).collect()
}

fn edit(request: Request) -> Option<(String, Option<String>)> {
    match request {
        Request::ProjectEdit { tree_id, name: None, root_cwd: None, make_folder: false, accent } => Some((tree_id, accent)),
        Request::ProjectEdit { .. } => Some(("more than a colour".into(), None)),
        _ => None,
    }
}

/// The next colour asked of the host, past any other request: all of them waited for under
/// one hang guard.
fn next_edit(asked: &mpsc::Receiver<Request>) -> Option<(String, Option<String>)> {
    let until = std::time::Instant::now() + COMES_GUARD;
    loop {
        let request = asked.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).ok()?;
        if let Some(edit) = edit(request) {
            return Some(edit);
        }
    }
}

/// The rows of Project ▸ Accent Colour, `checked` the one checked, all of them lit.
fn lit_with(checked: Option<&str>) -> Vec<(String, bool, bool)> {
    ["none", "teal", "purple", "pink"].iter().map(|c| (format!("project.accent.{c}"), checked == Some(*c), true)).collect()
}

/// A window on the host at `sock` (named "a") with its first project shown, and what agents
/// read of the project `name` with the colour `colour` (by the host's name for it).
fn painted_window(sock: &std::path::Path) -> (WindowHandle<ArmadaApp>, impl Fn(&str, Option<&str>) -> String) {
    let window = window_on(vec![local_host("a", sock)], None);
    assert!(comes_to(&window, "a", Some("shop")), "a's first project isn't shown");
    let host = ask(&window, |app, _| app.config.hosts[0].shown_label().to_string());
    let here = move |name: &str, colour: Option<&str>| match colour {
        Some(colour) => olo_kit::tr!("{} on {}, {}", name, host, tr(hue_name(colour))),
        None => olo_kit::tr!("{} on {}", name, host),
    };
    (window, here)
}

/// A colour's name as the menus write it, from the host's name for it.
fn hue_name(colour: &str) -> &'static str {
    match colour {
        "teal" => "Teal",
        "purple" => "Purple",
        "pink" => "Pink",
        other => panic!("no colour {other}"),
    }
}

/// A project's colour is shown where its name is and read with it: the location field
/// reads “Shop on a, Teal”, its menu's row for Shop reads Teal and Site's row nothing, and
/// the strip under the menu bar reads Teal. Purple from Project ▸ Accent Colour asks the
/// host, and the window follows its answer; the present colour asks nothing; a refusal is
/// said; a colour the host tells of later shows with nothing asked; and a colour this build
/// doesn't know reads as none and checks no row. (Faults it would catch: a colour drawn
/// that agents can't read, a colour drawn before or without the host's word, an edit asked
/// again for the colour already there, and an unknown name taken for a colour or sent back.)
#[test]
fn a_projects_accent_colour_is_shown_read_and_changed_from_the_project_menu() {
    use crate::projects::test_host::{open_field, press_key};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal")), painted("site", "Site", None)]));
    let asked = painted_host(&sock, trees.clone(), true);
    let (window, here) = painted_window(&sock);
    let here = |colour: Option<&str>| here("Shop", colour);
    assert!(comes_to_read(&window, &here(Some("teal")), Some(tr("Teal"))), "Teal isn't read: {:?}", read(&window));
    let menu = open_field(&window, tr("Switch project")).expect("the location field opened no menu");
    let swatches: Vec<(String, Option<String>)> =
        menu.items.iter().filter_map(|item| if let MenuItem::Action(a) = item { Some((a.label.to_string(), a.swatch_name.as_ref().map(|s| s.to_string()))) } else { None }).collect();
    assert!(swatches.contains(&("Shop".into(), Some(tr("Teal").into()))) && swatches.contains(&("Site".into(), None)), "the menu's rows: {swatches:?}");
    press_key(&window, "escape");
    assert_eq!(accent_menu(&window), (lit_with(Some("teal")), None));
    asked.try_iter().for_each(drop);

    // Purple chosen: asked of the host, and shown once it answers.
    assert!(ask(&window, |app, cx| app.command("project.accent.purple", cx)));
    assert!(comes_to_read(&window, &here(Some("purple")), Some(tr("Purple"))), "Purple isn't shown: {:?}", read(&window));
    // (Each answer is drawn only once the host has heard what it answers.)
    assert_eq!(edits(&asked), [edit_of("shop", "purple")]);
    assert_eq!(accent_menu(&window).0, lit_with(Some("purple")));
    // The present colour again asks nothing; then pink, refused: said, the colour as it was.
    ask(&window, |app, cx| {
        app.command("project.accent.purple", cx);
        app.command("project.accent.pink", cx);
    });
    let refused = olo_kit::tr!("The project’s accent colour wasn’t changed: {}", "the store is busy");
    assert!(comes_to_show(&window, &refused), "the refusal isn't said");
    // The background Activity read can fail after the colour change.
    ask(&window, |app, cx| {
        use crate::activity_tab::{ActivityMsg, Asked};
        let from = Arc::downgrade(app.conn.as_ref().unwrap());
        let asked = Asked { wanted: app.activity.wanted, sort: app.activity_order(), past: false, restart: false, fresh: Vec::new() };
        app.message(Msg::Activity(ActivityMsg::Listed(from, asked, Err("busy".into()))), cx);
    });
    assert!(shows(&window, &refused), "a background read replaced the refusal");
    assert_eq!(edits(&asked), [edit_of("shop", "pink")], "purple asked again, or pink not asked");
    assert_eq!(read(&window), (here(Some("purple")), Some(tr("Purple").to_owned())));
    // None chosen: cleared on the host, and no strip.
    ask(&window, |app, cx| app.command("project.accent.none", cx));
    assert!(comes_to_read(&window, &here(None), None), "None isn't shown: {:?}", read(&window));
    assert_eq!(edits(&asked), [edit_of("shop", "none")]);
    assert_eq!(accent_menu(&window).0, lit_with(Some("none")));

    // The host's news of a colour set elsewhere (`oa project accent`): shown, nothing asked.
    // (The fake host's projects match its news, as a real host's do, and each news is taken
    // only once the host has heard anything the window asked of it.)
    let told = |accent: Option<&'static str>| {
        let news = vec![painted("shop", "Shop", accent), painted("site", "Site", None)];
        *trees.lock().unwrap() = news.clone();
        calls_of(&window, move |app, cx| app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(news))), cx));
    };
    told(Some("teal"));
    assert!(comes_to_read(&window, &here(Some("teal")), Some(tr("Teal"))), "the host's news isn't shown: {:?}", read(&window));
    // A colour from a newer host: no colour here, no row checked, and choosing None asks.
    told(Some("orange"));
    assert!(comes_to_read(&window, &here(None), None), "an unknown colour is read: {:?}", read(&window));
    assert_eq!(accent_menu(&window).0, lit_with(None));
    assert!(!asked.try_iter().any(|r| matches!(r, Request::ProjectEdit { .. } | Request::TreeList)), "news asked the host again");
    ask(&window, |app, cx| app.command("project.accent.none", cx));
    assert_eq!(next_edit(&asked), Some(edit_of("shop", "none")), "None over an unknown colour");
    window.close();
}

/// Colours chosen faster than the host answers reach it one at a time, in the order they
/// were chosen, the last chosen last; nothing is drawn before the host answers. A colour
/// chosen while another is asked waits for its answer, kept or refused, in place of any
/// that waited, and is asked unless the answer says the host has it; the one being asked,
/// chosen again, leaves none waiting. (Faults it would catch: Teal chosen again while
/// Purple was asked, dropped as the colour drawn, so Purple stayed; Teal dropped as the
/// colour of the window's list, older than the answer once news of Site came between; Pink
/// left waiting once Purple was chosen again, and asked after it; two colours asked at
/// once, which can reach the host the wrong way round; a refusal that drops the colour
/// chosen after it; a colour drawn ahead of the host.)
#[test]
fn colours_chosen_quickly_reach_the_host_one_at_a_time_in_the_order_chosen() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-held-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal")), painted("site", "Site", None)]));
    let host = held_host(&sock, trees);
    let (window, here) = painted_window(&sock);
    let shop = |colour: &str| (here("Shop", Some(colour)), Some(tr(hue_name(colour)).to_owned()));
    let choose = |colours: &'static [&'static str]| ask(&window, move |app, cx| colours.iter().all(|c| app.command(&format!("project.accent.{c}"), cx)));
    assert!(comes_to_read(&window, &shop("teal").0, shop("teal").1.as_deref()));
    // (Each step starts with one colour, and the host hears it before more are chosen. By
    // then the window has taken the last step's answer, which can show no change.)

    // Purple asked and not answered: nothing drawn. Teal chosen again waits for its answer.
    assert!(choose(&["purple"]));
    let purple = host.asked("shop", "purple", "Purple wasn't asked");
    chosen_behind(&window, &["teal", "purple", "teal"], "a colour was asked while Purple was");
    assert_eq!(read(&window), shop("teal"), "drawn ahead of the host");
    purple.answer(true);
    host.asked("shop", "teal", "Teal, chosen while Purple was asked, wasn't asked after it").answer(true);
    assert!(comes_to_read(&window, &shop("teal").0, shop("teal").1.as_deref()), "Teal isn't shown: {:?}", read(&window));

    // Teal is chosen behind Purple, with news of Site in between (Shop Teal in it). Purple's
    // answer says Purple, so Teal is asked.
    assert!(choose(&["purple"]));
    let purple = host.asked("shop", "purple", "Purple wasn't asked");
    chosen_behind(&window, &["teal"], "Teal was asked while Purple was");
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(vec![painted("shop", "Shop", Some("teal")), painted("site", "Site Two", None)]))), cx));
    purple.answer(true);
    host.asked("shop", "teal", "Teal was dropped as the colour of the window's list, older than Purple's answer").answer(true);
    assert!(comes_to_read(&window, &shop("teal").0, shop("teal").1.as_deref()), "Teal isn't shown: {:?}", read(&window));

    // Purple, then Pink: asked in that order, Pink once Purple is answered.
    assert!(choose(&["purple"]));
    let purple = host.asked("shop", "purple", "Purple wasn't asked");
    chosen_behind(&window, &["pink"], "Pink was asked while Purple was");
    assert_eq!(read(&window), shop("teal"), "drawn ahead of the host");
    purple.answer(true);
    host.asked("shop", "pink", "Pink wasn't asked after Purple").answer(true);
    assert!(comes_to_read(&window, &shop("pink").0, shop("pink").1.as_deref()), "Pink isn't shown: {:?}", read(&window));

    // Purple, Pink, then Purple again: nothing waits once Purple is answered, and Teal,
    // chosen next, is the next colour asked.
    assert!(choose(&["purple"]));
    let purple = host.asked("shop", "purple", "Purple wasn't asked");
    chosen_behind(&window, &["pink", "purple"], "a colour was asked while Purple was");
    purple.answer(true);
    assert!(comes_to_read(&window, &shop("purple").0, shop("purple").1.as_deref()), "Purple isn't shown: {:?}", read(&window));
    assert!(choose(&["teal"]));
    host.asked("shop", "teal", "Pink was left waiting once Purple was chosen again").answer(true);
    assert!(comes_to_read(&window, &shop("teal").0, shop("teal").1.as_deref()), "Teal isn't shown: {:?}", read(&window));

    // Pink refused: said, and Purple, chosen meanwhile, asked all the same.
    assert!(choose(&["pink"]));
    let pink = host.asked("shop", "pink", "Pink wasn't asked");
    chosen_behind(&window, &["purple"], "Purple was asked while Pink was");
    pink.answer(false);
    let purple = host.asked("shop", "purple", "a refusal dropped the colour chosen after it");
    assert!(comes_to_show(&window, &olo_kit::tr!("The project’s accent colour wasn’t changed: {}", "the store is busy")), "the refusal isn't said");
    purple.answer(true);
    assert!(comes_to_read(&window, &shop("purple").0, shop("purple").1.as_deref()), "Purple isn't shown: {:?}", read(&window));
    window.close();
}

/// An answer that comes after the host's newer news of the project leaves that news: oa
/// sets Pink while Purple's answer is on its way, and the window stays Pink; so does the
/// daemon's status asked before the news and answered after it, whose live count is drawn.
/// (Faults it would catch: the late answer's projects, or the late status's, put Purple or
/// Teal back over Pink, till the next news; the late status's live count left undrawn.)
#[test]
fn a_late_answer_leaves_the_hosts_newer_news() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-late-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal"))]));
    let host = held_host(&sock, trees);
    let (window, here) = painted_window(&sock);
    let shop = |colour: &str| (here("Shop", Some(colour)), Some(tr(hue_name(colour)).to_owned()));
    assert!(ask(&window, |app, cx| app.command("project.accent.purple", cx)));
    let purple = host.asked("shop", "purple", "Purple wasn't asked");
    // (The daemon's status is asked now, as the window asks it, and answered after the news.)
    let (from, asked) = ask(&window, |app, _| (Arc::downgrade(app.conn.as_ref().unwrap()), app.pushed.count()));
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(vec![painted("shop", "Shop", Some("pink"))]))), cx));
    assert!(comes_to_read(&window, &shop("pink").0, shop("pink").1.as_deref()), "the news isn't shown: {:?}", read(&window));
    // (The late status has its own live count, drawn though its list is older than the news.)
    let mut late = painted_status(true);
    late.live_agents = 3;
    // (Who the status line names, as the window has it: the handle signed in, else the host's
    // account.)
    let who = ask(&window, |app, _| Some(app.config.user.handle.trim().to_owned()).filter(|me| !me.is_empty()).or_else(|| app.status.as_ref().map(|s| s.user.clone())).unwrap_or_default());
    let live = olo_kit::tr!("{} · {} live · v{}", who, 3, late.version);
    ask(&window, move |app, cx| app.message(Msg::StatusLoaded(from, asked, Some(Box::new((late, vec![painted("shop", "Shop", Some("teal"))])))), cx));
    // (Read once the window has drawn what the status changed, with no wait: nothing else
    // would draw it.)
    let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert_eq!(said(&nodes), shop("pink"), "the late status put back its colour");
    let lines: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).filter(|n| n.contains(" · ")).collect();
    assert!(lines.contains(&live.as_str()), "the late status's live count isn't drawn: {lines:?}");
    // (Teal, chosen now, is asked once Purple's answer is taken: when it is heard, that
    // answer has been.)
    chosen_behind(&window, &["teal"], "Teal was asked while Purple was");
    purple.answer(true);
    let teal = host.asked("shop", "teal", "Teal wasn't asked after Purple");
    assert_eq!(read(&window), shop("pink"), "the late answer put back its colour");
    teal.answer(true);
    assert!(comes_to_read(&window, &shop("teal").0, shop("teal").1.as_deref()), "Teal isn't shown: {:?}", read(&window));
    window.close();
}

/// A refusal that comes once the window shows another project names the project it was
/// for. (Fault it would catch: “The project’s accent colour wasn’t changed” under Site,
/// for Shop's colour.)
#[test]
fn a_refusal_names_its_project_once_the_window_shows_another() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-named-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal")), painted("site", "Site", None)]));
    let host = held_host(&sock, trees);
    let (window, _) = painted_window(&sock);
    assert!(ask(&window, |app, cx| app.command("project.accent.pink", cx)));
    let pink = host.asked("shop", "pink", "Pink wasn't asked");
    ask(&window, |app, cx| app.message(Msg::SelectTree(1), cx));
    assert!(comes_to(&window, "a", Some("site")), "Site isn't shown");
    pink.answer(false);
    assert!(comes_to_show(&window, &olo_kit::tr!("The accent colour of “{}” wasn’t changed: {}", "Shop", "the store is busy")), "the refusal doesn't name Shop");
    window.close();
}

/// A colour chosen on a host while another colour is asked there still reaches that host
/// when the window goes to another host, and when it comes back. Each host has its own
/// colours asked, one at a time for each project. An answer from one host never counts for
/// the other, and reaches the window only on the visit that asked. (Faults it would catch:
/// Pink, chosen on a while Purple was asked, dropped when the window went to b; a's answer
/// taken for b's Shop, which has the same id; b's Shop waiting for a's answer; Teal, chosen
/// back on a while Pink was asked, asked beside Pink or taken as the colour the window
/// already shows; the refusal not said; Teal asked on the host's own connection in place
/// of the window's visit, whose answer the window then never takes.)
#[test]
fn a_colour_waiting_on_a_host_reaches_it_while_the_window_is_on_another() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-hosts-test");
    let (sock_a, sock_b) = (dir.join("a.sock"), dir.join("b.sock"));
    let a = held_host(&sock_a, Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal"))])));
    let b = held_host(&sock_b, Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("pink"))])));
    let window = window_on(vec![local_host("a", &sock_a), local_host("b", &sock_b)], None);
    assert!(comes_to(&window, "a", Some("shop")), "a's Shop isn't shown");
    let hosts = ask(&window, |app, _| app.config.hosts.iter().map(|h| h.shown_label().to_string()).collect::<Vec<_>>());
    let shop = |on: usize, colour: &str| (olo_kit::tr!("{} on {}, {}", "Shop", hosts[on], tr(hue_name(colour))), Some(tr(hue_name(colour)).to_owned()));
    let choose = |colour: &'static str| assert!(ask(&window, move |app, cx| app.command(&format!("project.accent.{colour}"), cx)), "{colour} wasn't taken");

    // On a, Purple is asked and not answered, and Pink is chosen behind it.
    choose("purple");
    let purple = a.asked("shop", "purple", "Purple wasn't asked of a");
    chosen_behind(&window, &["pink"], "Pink was asked of a while Purple was");
    // On b, whose Shop is Pink, a keeps Purple and is then asked for Pink.
    ask(&window, |app, cx| app.message(Msg::SelectHost(1), cx));
    assert!(comes_to(&window, "b", Some("shop")), "b's Shop isn't shown");
    purple.answer(true);
    let pink = a.asked("shop", "pink", "Pink, chosen on a, wasn't asked of a once the window was on b");
    assert_eq!(read(&window), shop(1, "pink"), "a's answer was taken for b's Shop");
    // b's Shop has its own colours, asked at once.
    choose("teal");
    b.asked("shop", "teal", "b's Shop waited for a's").answer(true);
    assert!(comes_to_read(&window, &shop(1, "teal").0, shop(1, "teal").1.as_deref()), "b's Teal isn't shown: {:?}", read(&window));

    // Back on a, with Pink still asked, Teal waits for Pink's answer. a's news of Purple
    // comes meanwhile. Pink's answer is a refusal, which is said; then Teal is asked, and
    // its answer, on this visit, shows it.
    ask(&window, |app, cx| app.message(Msg::SelectHost(0), cx));
    assert!(comes_to(&window, "a", Some("shop")), "a's Shop isn't shown again");
    chosen_behind(&window, &["teal"], "Teal, chosen back on a, was asked while Pink was, or taken as the colour the window shows");
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(vec![painted("shop", "Shop", Some("purple"))]))), cx));
    assert!(comes_to_read(&window, &shop(0, "purple").0, shop(0, "purple").1.as_deref()), "a's news of Purple isn't shown: {:?}", read(&window));
    pink.answer(false);
    let teal = a.asked("shop", "teal", "Teal, chosen back on a while Pink was asked, wasn't asked after it");
    assert!(comes_to_show(&window, &olo_kit::tr!("The project’s accent colour wasn’t changed: {}", "the store is busy")), "the refusal isn't said");
    teal.answer(true);
    assert!(comes_to_read(&window, &shop(0, "teal").0, shop(0, "teal").1.as_deref()), "a's Teal isn't shown: {:?}", read(&window));
    window.close();
}

/// A host connected again keeps none of the colours asked on the connection that has gone.
/// A colour chosen on the new connection is asked at once, though the old connection's
/// colour is still to be answered, and that late answer leaves the new connection's colours
/// alone. (Faults it would catch: Pink waiting for Purple's answer on the old connection;
/// that answer taken for Pink's, so None, chosen behind Pink, was asked beside it.)
#[test]
fn a_host_connected_again_keeps_nothing_of_the_last_connections_colours() {
    use crate::projects::test_host::{ended, watched};
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-again-test");
    let sock = dir.join("a.sock");
    let host = held_host(&sock, Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal"))])));
    let (window, here) = painted_window(&sock);
    let choose = |colour: &'static str| assert!(ask(&window, move |app, cx| app.command(&format!("project.accent.{colour}"), cx)), "{colour} wasn't taken");
    let link = |app: &ArmadaApp| Arc::as_ptr(app.conn.as_ref().unwrap().calls()) as usize;
    // (The test watches Purple's answer until the window has taken it.)
    let (taken, purple_taken) = watched(&window, |app, cx| app.command("project.accent.purple", cx));
    assert!(taken, "Purple wasn't taken");
    let purple = host.asked("shop", "purple", "Purple wasn't asked");

    // The connection is lost and made again, with Purple still to be answered on the old one.
    let gone = ask(&window, move |app, cx| {
        let gone = link(app);
        let generation = app.connections.generation("a").unwrap();
        app.message(Msg::HostLost("a".into(), generation, String::new()), cx);
        gone
    });
    assert!(comes_to(&window, "a", Some("shop")), "a isn't connected again");
    assert_ne!(ask(&window, move |app, _| link(app)), gone, "the connection wasn't made again");
    choose("pink");
    let pink = host.next();
    assert_eq!(pink.edit, edit_of("shop", "pink"), "Pink, chosen on the new connection, waited for the last one's Purple");

    // Purple's late answer is taken. None, chosen now, waits for Pink's answer, and is shown.
    purple.answer(true);
    ended(&purple_taken);
    chosen_behind(&window, &["none"], "None was asked while Pink was: the last connection's late answer took Pink's place");
    pink.answer(true);
    host.asked("shop", "none", "None wasn't asked after Pink").answer(true);
    assert!(comes_to_read(&window, &here("Shop", None), None), "None isn't shown: {:?}", read(&window));
    window.close();
}

/// A menu open over one project goes when another project comes into the window (an
/// agent drives it there, or the Helm comes up), choosing nothing: Project's menu, and the
/// location field's. Opened again, it is the new project's. The Helm's own menus stay open
/// when the project it hides changes. (Faults it would catch: Project ▸ Accent Colour, opened
/// over Shop, still checking Shop's colour over Site, and its choice going to Site; the
/// Helm's View menu put away when the project it hides is removed.)
#[test]
fn a_menu_open_over_one_project_goes_when_another_comes_in() {
    use crate::projects::test_host::open_field;
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-menus-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal")), painted("site", "Site", Some("pink"))]));
    let asked = painted_host(&sock, trees, true);
    let (window, here) = painted_window(&sock);
    let open = |window: &WindowHandle<ArmadaApp>| ask(window, |_, cx| olo_kit::menu::open_menus(cx));
    assert!(ask(&window, |_, cx| olo_kit::menu::open_bar_menu_titled(cx, tr("Project"))), "the bar has no Project menu");
    assert_eq!(accent_rows(&open(&window)).0, lit_with(Some("teal")));
    ask(&window, |app, cx| app.message(Msg::SelectTree(1), cx));
    assert!(comes_to(&window, "a", Some("site")), "Site isn't shown");
    assert!(open(&window).is_empty(), "the menu opened over Shop is still open");
    assert!(comes_to_read(&window, &here("Site", Some("pink")), Some(tr("Pink"))), "Site's colour isn't kept: {:?}", read(&window));
    asked.try_iter().for_each(drop);
    assert!(ask(&window, |_, cx| olo_kit::menu::open_bar_menu_titled(cx, tr("Project"))));
    assert_eq!(accent_rows(&open(&window)).0, lit_with(Some("pink")), "opened again, the menu isn't Site's");
    assert!(ask(&window, |app, cx| app.command("project.accent.purple", cx)));
    assert_eq!(next_edit(&asked), Some(edit_of("site", "purple")));
    assert!(comes_to_read(&window, &here("Site", Some("purple")), Some(tr("Purple"))), "Purple isn't Site's: {:?}", read(&window));

    // The location field's menu, and the Helm coming up.
    assert!(open_field(&window, tr("Switch project")).is_some(), "the location field opened no menu");
    ask(&window, |app, cx| app.message(Msg::SelectTree(0), cx));
    assert!(comes_to(&window, "a", Some("shop")), "Shop isn't shown");
    assert!(open(&window).is_empty(), "the location field's menu opened over Site is still open");
    assert!(ask(&window, |_, cx| olo_kit::menu::open_bar_menu_titled(cx, tr("Project"))));
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(ask(&window, |app, _| app.helm.active), "the Helm didn't come up");
    assert!(open(&window).is_empty(), "the Project menu stayed over the Helm");
    // The Helm's View menu stays open while the project it hides is removed.
    assert!(ask(&window, |_, cx| olo_kit::menu::open_bar_menu_titled(cx, tr("View"))), "the Helm has no View menu");
    let left = ask(&window, |app, cx| {
        app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(vec![painted("site", "Site", Some("purple"))]))), cx);
        app.active_tree.clone()
    });
    assert_eq!(left.as_deref(), Some("site"), "the Helm's project isn't the one left");
    let titles: Vec<String> = open(&window).iter().map(|m| m.title.to_string()).collect();
    assert_eq!(titles, [tr("View")], "the Helm's View menu went with the project it hides");
    window.close();
}

/// In the Helm, which hides the project and keeps its connection, the project's commands
/// are refused, an agent's as a person's, and ask nothing; back in the project they act.
/// (Faults it would catch: an agent's colour, new name or folder going to the project the
/// Helm hides, and a refused command answered as done.)
#[test]
fn the_helm_refuses_the_hidden_projects_commands() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-helm-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal"))]));
    let asked = painted_host(&sock, trees, true);
    let (window, _) = painted_window(&sock);
    ask(&window, |app, cx| app.command("helm", cx));
    assert!(ask(&window, |app, _| app.helm.active), "the Helm didn't come up");
    asked.try_iter().for_each(drop);
    let taken = calls_of(&window, |app, cx| ["project.accent.purple", "project.accent.none", "project.rename", "project.folder"].map(|command| app.command(command, cx)));
    assert_eq!(taken, [false; 4], "the Helm took the hidden project's commands");
    assert!(!asked.try_iter().any(|r| matches!(r, Request::ProjectEdit { .. })), "the Helm asked the host to change the hidden project");
    ask(&window, |app, cx| app.command("project", cx));
    assert!(comes_to(&window, "a", Some("shop")), "Shop isn't shown");
    assert!(ask(&window, |app, cx| !app.helm.active && app.command("project.accent.purple", cx)));
    assert_eq!(next_edit(&asked), Some(edit_of("shop", "purple")));
    window.close();
}

/// The strip moves nothing: everything else in the window is where it is without a colour,
/// at the window's size and in a vertical half (where the sidebar has gone and the strip
/// alone shows the colour, so agents read it there). It is drawn only where 6 pt of ground
/// lie under it: with the sidebar shown, from 356 points, where the sidebar's head row is
/// full height; folded, from 270. (Faults it would catch: a strip laid out as a row that
/// pushes the window's content down, and one drawn on a short head row's location field.)
#[test]
fn the_accent_strip_moves_nothing_and_leaves_a_short_window() {
    use crate::projects::test_host::drawn_sized;
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-strip-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", Some("teal"))]));
    let _asked = painted_host(&sock, trees, true);
    let window = window_on(vec![local_host("a", &sock)], None);
    assert!(comes_to(&window, "a", Some("shop")), "a's first project isn't shown");
    let told = |accent: Option<&'static str>| {
        ask(&window, move |app, cx| app.message(Msg::Push(Box::new(ServerPush::TreesUpdated(vec![painted("shop", "Shop", accent)]))), cx));
    };
    // (Each node's place, its words and its value, the field's colour and the strip left out.)
    let frames = |nodes: &[olo_kit_base::commands::UiNode]| -> Vec<String> {
        let strip = strip(nodes);
        nodes
            .iter()
            .filter(|n| Some(*n) != strip.as_ref())
            .map(|n| {
                let value = if n.role == "ComboBox" && n.name.as_deref() == Some(tr("Switch project")) { None } else { n.value.as_deref() };
                format!("{} {:?} {value:?} {:.2},{:.2} {:.2}×{:.2}", n.role, n.name.as_deref().unwrap_or(""), n.x, n.y, n.width, n.height)
            })
            .collect()
    };
    for (w, h) in [(1060.0, 680.0), (632.0, 760.0)] {
        told(Some("teal"));
        let (coloured, _) = drawn_sized(&window, w, h, |nodes| strip(nodes).is_some());
        let band = strip(&coloured).expect("no strip");
        assert_eq!(band.value.as_deref(), Some(tr("Teal")), "{w} × {h}");
        assert!(band.width >= w - 1.0 && band.height == accent::STRIP, "{w} × {h}: the strip is {band:?}");
        told(None);
        let (plain, _) = drawn_sized(&window, w, h, |nodes| strip(nodes).is_none());
        assert_eq!(frames(&coloured), frames(&plain), "{w} × {h}: the strip moved something");
    }
    told(Some("teal"));
    let field = |nodes: &[olo_kit_base::commands::UiNode]| nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Switch project")));
    for (w, h, drawn) in [(1060.0, 356.0, true), (1060.0, 355.0, false), (632.0, 271.0, true), (632.0, 269.0, false)] {
        let (nodes, _) = drawn_sized(&window, w, h, |nodes| strip(nodes).is_some() == drawn);
        assert_eq!(strip(&nodes).is_some(), drawn, "a window {w} × {h}");
        assert_eq!(field(&nodes), w > 1000.0, "a window {w} × {h}: the sidebar isn't as meant");
    }
    window.close();
}

/// On a host that makes projects but keeps no colours, Project ▸ Accent Colour is dimmed and
/// says why, and its commands ask nothing. (Faults it would catch: a colour offered by a
/// host that would answer as if it had kept it, and a dimmed submenu that doesn't say why.)
#[test]
fn a_host_without_accent_colours_dims_the_submenu_and_says_why() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("accent-old-test");
    let sock = dir.join("a.sock");
    let trees = Arc::new(Mutex::new(vec![painted("shop", "Shop", None)]));
    let asked = painted_host(&sock, trees, false);
    let window = window_on(vec![local_host("a", &sock)], None);
    assert!(comes_to(&window, "a", Some("shop")), "a's first project isn't shown");
    let dimmed: Vec<_> = ["none", "teal", "purple", "pink"].iter().map(|c| (format!("project.accent.{c}"), *c == "none", false)).collect();
    assert_eq!(accent_menu(&window), (dimmed, Some(crate::projects::update_first().to_owned())));
    asked.try_iter().for_each(drop);
    assert!(!calls_of(&window, |app, cx| app.command("project.accent.teal", cx)), "a colour on a host without colours was answered as done");
    assert!(!asked.try_iter().any(|r| matches!(r, Request::ProjectEdit { .. })), "a host without colours was asked for one");
    window.close();
}
