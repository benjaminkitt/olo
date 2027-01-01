//! The host's projects as the window shows them (ARMADA-HOST-12; Ben, 2026-12-08: "change
//! this so that it is projects list instead, and require a project being created/selected
//! before i can start lead or open terminal so everything should be in a project"). A
//! project is what the daemon and `oa` call a tree: its name is the person's, its id the
//! daemon's (`olo_armada_proto::project`).

use std::{borrow::Cow, path::Path};

use olo_armada_proto::TreeSummary;
use olo_armada_proto::project::{OLD_TERMINALS, OLD_TERMINALS_NAME};
use olo_kit::menu::{DetailText, DetailTone};

/// What the status line says where a terminal or a lead is asked for with no project.
pub(crate) fn no_project() -> String {
    olo_kit::words::tr("Create a project first: Project ▸ New Project…").to_owned()
}

/// What Project Folder… says at its right, disabled with Rename Project…, on a host whose
/// daemon is older than projects (it can't change one: Armada ▸ Set Up This Host Again…
/// updates it).
pub(crate) fn update_first() -> &'static str {
    olo_kit::words::tr("update the host first")
}

/// The projects shown, in the host's order. Where the host's daemon makes projects
/// (`makes_projects`), every one it lists: it has taken the empty tree of terminals away
/// already, and the "Terminals" it keeps with no agents holds what a person keeps there (a
/// Vault item, a pin, a job), to be reached here. On a daemon from before, all but that
/// tree of terminals an older app made, where it holds no agent.
pub(crate) fn shown(trees: &[TreeSummary], makes_projects: bool) -> impl Iterator<Item = &TreeSummary> {
    trees.iter().filter(move |t| makes_projects || !(t.tree_id == OLD_TERMINALS && t.total_agents == 0))
}

/// Whether `tree_id` is a project shown (as [`shown`] says, by the same daemon).
pub(crate) fn is_shown(trees: &[TreeSummary], tree_id: &str, makes_projects: bool) -> bool {
    shown(trees, makes_projects).any(|t| t.tree_id == tree_id)
}

/// A project's name as the window says it: that tree of terminals, on a daemon from before,
/// "Terminals" (as one that knows projects names it).
pub(crate) fn name(tree: &TreeSummary) -> &str {
    if tree.tree_id == OLD_TERMINALS && tree.name == OLD_TERMINALS { OLD_TERMINALS_NAME } else { &tree.name }
}

/// How many of a project's agents run, as its row in the picker's menu says it at its right
/// ("2 of 3 running"), and how many need the person (its agents, and its pins that ask or
/// wait on them), in the warning's tone.
pub(crate) fn running(tree: &TreeSummary, current: Option<usize>) -> DetailText {
    let prefix = running_words(tree);
    let status = requests(current.unwrap_or(tree.attention_count + tree.pins_wanting)).map(|s| (s.into(), DetailTone::Warning));
    let prefix = if status.is_some() { format!("{prefix} · ") } else { prefix };
    DetailText { prefix: prefix.into(), status }
}

pub(crate) fn requests(n: usize) -> Option<String> {
    (n != 0).then(|| olo_kit::words::count(n as u64, "1 needs you", "{n} need you"))
}

/// What the closed location field's amber mark says of the projects other than the one shown
/// (`others`: each one's name and how many of its agents and pins want the person): how
/// many that is, all told, and its tip: how many projects ("2 other projects need you"),
/// or the one by name. None where none of them want the person.
pub(crate) fn others_need<'a>(others: impl IntoIterator<Item = (&'a str, usize)>) -> Option<(String, String)> {
    let needing: Vec<(&str, usize)> = others.into_iter().filter(|(_, n)| *n > 0).collect();
    let count: usize = needing.iter().map(|(_, n)| n).sum();
    let tip = match needing.as_slice() {
        [] => return None,
        [(one, _)] => olo_kit::tr!("“{}” needs you", one),
        many => olo_kit::words::count(many.len() as u64, "1 other project needs you", "{n} other projects need you"),
    };
    Some((count.to_string(), tip))
}

/// How many of a project's agents run, as the sidebar's heading over them says it.
pub(crate) fn running_said(tree: &TreeSummary) -> String {
    running_words(tree)
}

fn running_words(tree: &TreeSummary) -> String {
    match (tree.live_agents, tree.total_agents) {
        (_, 0) => olo_kit::words::tr("no agents").to_owned(),
        (0, _) => olo_kit::words::tr("none running").to_owned(),
        (live, total) if live >= total => olo_kit::words::count(live as u64, "1 running", "{n} running"),
        (live, total) => olo_kit::tr!("{} of {} running", live, total),
    }
}

/// Display a path under the connected host's home as `~` or `~/…`.
pub(crate) fn shown_path<'a>(path: &'a str, home: &str) -> Cow<'a, str> {
    if home.is_empty() {
        return Cow::Borrowed(path);
    }
    match Path::new(path).strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => Cow::Borrowed("~"),
        Ok(rest) => Cow::Owned(format!("~/{}", rest.display())),
        Err(_) => Cow::Borrowed(path),
    }
}

/// The picker's tip: the project's agents and its folder, in more words than its row has.
pub(crate) fn tip(tree: &TreeSummary, home: &str) -> String {
    let agents = match (tree.live_agents, tree.total_agents) {
        (_, 0) => olo_kit::words::tr("No agents").to_owned(),
        (_, 1) => olo_kit::tr!("{} of 1 agent running", tree.live_agents.min(1)),
        (live, total) => olo_kit::tr!("{} of {} agents running", live.min(total), total),
    };
    olo_kit::tr!("{}, in {}. Its id, for oa: {}", agents, shown_path(&tree.root_cwd, home), tree.tree_id)
}

/// A host's daemon for the window's tests of projects, on a socket of its own.
#[cfg(test)]
pub(crate) mod test_host {
    use std::io::{BufRead, Read, Write};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use olo_armada_proto::files::{FILES_HEADER, FileAnswer, FileAsk, FileHeader};
    use olo_armada_proto::{DaemonStatus, Request, ResponseData, RpcEnvelope, RpcReply, TreeSummary};
    use olo_kit::{Cx, View, WindowHandle};

    pub(crate) const WAIT: Duration = Duration::from_secs(60);

    /// What the daemon answers a request with: its data, or its refusal's code and words.
    pub(crate) type Answer = Result<ResponseData, (String, String)>;

    /// The daemon on `sock`: each request answered by `answer`, and told, as asked, to what
    /// it gives back. Its line of news is kept open, with nothing on it. A file put is taken,
    /// but for one named "refused…".
    pub(crate) fn serve(sock: &Path, answer: impl Fn(&Request) -> Answer + Send + Sync + 'static) -> mpsc::Receiver<Request> {
        serve_on(std::os::unix::net::UnixListener::bind(sock).unwrap(), answer)
    }

    pub(crate) struct Host {
        path: PathBuf,
        listener: Arc<UnixListener>,
        ended: mpsc::Receiver<()>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    static HOSTS: Mutex<Vec<Host>> = Mutex::new(Vec::new());

    /// A window can keep using a host after the test drops its request
    /// receiver. Stop accepting when the test removes the socket folder.
    pub(crate) fn stop_in(folder: &Path) {
        let hosts: Vec<_> = HOSTS.lock().unwrap().extract_if(.., |host| host.path.starts_with(folder)).collect();
        drop(hosts);
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // SAFETY: the Arc keeps this listener open. On Linux shutdown
            // wakes accept even if no client ever connected.
            let result = unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
            if result != 0 || self.ended.recv_timeout(WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                if !std::thread::panicking() {
                    panic!("the test listener at {} did not stop", self.path.display());
                }
                return;
            }
            if let Err(panic) = self.worker.take().unwrap().join()
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(panic);
            }
        }
    }

    pub(crate) fn listen(listener: UnixListener, serve: impl FnOnce(&UnixListener) + Send + 'static) -> Host {
        let path = listener.local_addr().unwrap().as_pathname().unwrap().to_owned();
        let listener = Arc::new(listener);
        let listening = listener.clone();
        let (running, ended) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _running = running;
            serve(&listening);
        });
        Host { path, listener, ended, worker: Some(worker) }
    }

    pub(crate) fn serve_on(listener: UnixListener, answer: impl Fn(&Request) -> Answer + Send + Sync + 'static) -> mpsc::Receiver<Request> {
        let (tx, asked) = mpsc::channel();
        let host = listen(listener, move |listening| {
            let answer = Arc::new(answer);
            for stream in listening.incoming().map_while(Result::ok) {
                let (tx, answer) = (tx.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    let mut from = std::io::BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if from.read_line(&mut line).map_or(true, |n| n == 0) {
                            return;
                        }
                        if let Some(FileHeader { ask: FileAsk::Put { handle, name, size, .. }, .. }) = line.strip_prefix(FILES_HEADER).and_then(|header| serde_json::from_str(header).ok()) {
                            let refused = name.starts_with("refused");
                            let mut say = |answer: FileAnswer| drop(out.write_all(format!("{}\n", serde_json::to_string(&answer).unwrap()).as_bytes()));
                            say(if refused { FileAnswer::refused("io", "the disk is full") } else { FileAnswer::go_on() });
                            let _ = std::io::copy(&mut from.by_ref().take(size), &mut std::io::sink());
                            if !refused {
                                say(FileAnswer { path: Some(format!("/state/agents/{handle}/files/{name}")), ..FileAnswer::go_on() });
                            }
                            return;
                        }
                        let Ok(env) = serde_json::from_str::<RpcEnvelope>(&line) else { continue };
                        let reply = match answer(&env.request) {
                            Ok(data) => RpcReply::ok(env.id, data),
                            Err((code, words)) => RpcReply::err(env.id, code, words),
                        };
                        let _ = tx.send(env.request);
                        if out.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        HOSTS.lock().unwrap().push(host);
        asked
    }

    #[test]
    fn dropping_the_private_host_folder_stops_its_listener() {
        let dir = crate::test_dir::TestDir::new("project-host");
        let asked = serve(&dir.join("d.sock"), |_| Ok(ResponseData::Ok));
        drop(dir);
        assert!(matches!(asked.try_recv(), Err(mpsc::TryRecvError::Disconnected)), "the host still accepts requests after its folder is gone");
    }

    /// The daemon's status, as one that makes projects says it (`projects`) or one from before.
    pub(crate) fn status(projects: bool) -> DaemonStatus {
        serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "zoe", "home": "/home/zoe",
            "uptime_secs": 1, "trees": 1, "live_agents": 0, "connected_users": 1, "ordered_views": true, "projects": projects
        }))
        .unwrap()
    }

    pub(crate) fn project(id: &str, name: &str, total: usize) -> TreeSummary {
        TreeSummary {
            tree_id: id.into(),
            name: name.into(),
            root_cwd: format!("/home/zoe/src/{id}"),
            owner_role_handle: None,
            lead: None,
            total_agents: total,
            live_agents: 0,
            attention_count: 0,
            pins_wanting: 0,
            accent: None,
        }
    }

    #[test]
    fn the_project_picker_counts_running_agents_and_requests_in_its_language() {
        let Some(language) = alone_in_each(&["de", "ru"], "projects::test_host::the_project_picker_counts_running_agents_and_requests_in_its_language") else { return };
        olo_kit::words::set(&language);
        let mut tree = project("shop", "Shop", 1);
        tree.live_agents = 1;
        if language == "de" {
            assert_eq!(super::running(&tree, None).prefix.as_str(), "1 läuft");
            tree.total_agents = 2;
            tree.live_agents = 2;
            assert_eq!(super::running_said(&tree), "2 laufen");
        } else {
            tree.pins_wanting = 21;
            assert_eq!(super::running(&tree, None).status.unwrap().0.as_str(), "21 ждёт вас");
            assert_eq!(super::running(&tree, Some(22)).status.unwrap().0.as_str(), "22 ждут вас");
        }
    }

    /// `f` run on `window`'s looper, once what it changed is drawn. Never for what may close
    /// the window (a dialog's Create, whose host answers by closing it): its answer to a
    /// thread can be taken before the window draws (the looper draws when its queue is dry,
    /// or 4 ms into a busy spell), and a closed window never draws again, so this panics
    /// with `Disconnected`. Send that with `WindowHandle::update`, and wait for what the
    /// window reports.
    pub(crate) fn ask<V: View, R: Send + 'static>(window: &WindowHandle<V>, f: impl FnOnce(&mut V, &mut Cx<V>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        window.update(move |view, cx| {
            let answer = f(view, cx);
            cx.after_flush(move |_| {
                let _ = tx.send(answer);
            });
        });
        rx.recv_timeout(WAIT).expect("the window's looper answers")
    }

    /// Whether `window` comes to show something named `words` (as agents read it), in time.
    pub(crate) fn comes_to_show<V: View>(window: &WindowHandle<V>, words: &str) -> bool {
        let words = words.to_owned();
        drawn_until(window, move |nodes| contains(nodes, &words).then_some(())).is_some()
    }

    /// Whether `window` shows something named `words`, or holding them as its value.
    pub(crate) fn shows<V: View>(window: &WindowHandle<V>, words: &str) -> bool {
        contains(&olo_kit::lint::nodes(window), words)
    }

    fn contains(nodes: &[olo_kit_base::commands::UiNode], words: &str) -> bool {
        nodes.iter().any(|n| n.name.as_deref() == Some(words) || n.value.as_deref() == Some(words))
    }

    /// Armada's window made `width` wide and 680 high, the agents' list put away, once it
    /// is drawn so and `found` holds of what it draws: those nodes, and whether its tabs are
    /// folded into their pop-up there.
    pub(crate) fn drawn_at(window: &WindowHandle<crate::ArmadaApp>, width: f32, found: impl Fn(&[olo_kit_base::commands::UiNode]) -> bool) -> (Vec<olo_kit_base::commands::UiNode>, bool) {
        drawn_sized(window, width, 680.0, found)
    }

    /// [`drawn_at`], `height` high.
    pub(crate) fn drawn_sized(
        window: &WindowHandle<crate::ArmadaApp>,
        width: f32,
        height: f32,
        found: impl Fn(&[olo_kit_base::commands::UiNode]) -> bool,
    ) -> (Vec<olo_kit_base::commands::UiNode>, bool) {
        ask(window, move |app, cx| {
            app.side_pane.show_rest();
            let now = cx.viewport_size();
            if (f32::from(now.width) - width).abs() >= 0.5 || (f32::from(now.height) - height).abs() >= 0.5 {
                cx.resize_window(olo_kit::size(olo_kit::px(width), olo_kit::px(height)));
            }
            cx.invalidate();
        });
        // The display sends the new size on another thread. Once it arrives, compare
        // two flushed trees and check the Section menu against the same frame's tabs.
        let what = format!("Armada to draw the requested controls at {width} × {height}");
        olo_kit::lint::until_drawn(window, &what, |_, cx| !cx.resize_pending());
        let until = std::time::Instant::now() + WAIT;
        let mut last = None;
        loop {
            let (nodes, tabs_folded) = olo_kit::lint::drawn(window, |cx| {
                let tabs_folded = cx.update_main_view::<crate::ArmadaApp, _>(|app, _| app.tabs_folded).expect("Armada's main view");
                (olo_kit::agent::tree(cx).nodes, tabs_folded)
            });
            assert!(std::time::Instant::now() < until, "waiting for {what}: {:?}", nodes.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>());
            if last.as_ref() == Some(&nodes) {
                let folded = nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(olo_kit::words::tr("Section")));
                if folded == tabs_folded && found(&nodes) {
                    return (nodes, folded);
                }
                // Some pages still await a worker. Sleep until the window changes.
                olo_kit::lint::until_drawn(window, &what, move |app, cx| app.tabs_folded != tabs_folded || olo_kit::agent::tree(cx).nodes != nodes);
                last = None;
            } else {
                last = Some(nodes);
            }
        }
    }

    /// How much less of the window a page other than the agent's has beside the sidebar than
    /// folded, its two sides together: `WINDOW_INSET` in from each, and folded `SPACING`, as
    /// Section over it is.
    pub(crate) const PAGE_EDGES: f32 = 2.0 * (olo_kit::metrics::WINDOW_INSET - olo_kit::metrics::SPACING);

    /// The Section menu replaces the sidebar on narrow windows. Compare
    /// the same page with the sidebar hidden and beside it, as wide in both. (Not the
    /// agent's page: any other stands [`PAGE_EDGES`] farther in beside the sidebar.)
    pub(crate) fn folded_and_not(
        window: &WindowHandle<crate::ArmadaApp>,
        found: impl Fn(&[olo_kit_base::commands::UiNode]) -> bool + Copy,
    ) -> (Vec<olo_kit_base::commands::UiNode>, Vec<olo_kit_base::commands::UiNode>) {
        let width = 680.;
        ask(window, |app, _| app.side_pane.set_collapsed(true));
        let (folded, is) = drawn_at(window, width, found);
        let side = ask(window, |app, _| {
            app.side_pane.set_collapsed(false);
            app.side_pane.width()
        });
        let (unfolded, isnt) = drawn_at(window, width + side + PAGE_EDGES, found);
        assert!(is && !isnt, "expected Section only at {width} with the sidebar hidden");
        (folded, unfolded)
    }

    /// A page's width, what shows there, and whether it does: one of [`folded_shows`]'s probes.
    pub(crate) type Probe<'a> = (f32, &'a str, &'a dyn Fn(&[olo_kit_base::commands::UiNode]) -> bool);

    /// A page's parts by its own width where the tabs fold wide: each `(page width, what
    /// shows there, its words)` of `probes`, the window that page's width with its tabs folded
    /// into their pop-up and the agents' list put away, `height` high, is drawn and `shows`
    /// holds of it. Each width is a few points past where a part comes: by the width the page
    /// is told, folded, it came 16 points later (found-6). Panics, naming it, where the tabs
    /// aren't folded there.
    pub(crate) fn folded_shows(window: &WindowHandle<crate::ArmadaApp>, height: f32, probes: &[Probe]) {
        // (In a language of its own, read once a window is open: the headless program
        // takes `$OLO_LANGUAGE` as it starts. The tabs' pop-up is named in it.)
        if let Ok(language) = std::env::var("OLO_LANGUAGE") {
            assert_ne!(olo_kit::words::tr("Section"), "Section", "not in {language}: no catalog for it in Olo's data?");
        }
        // (The agents' list put away, as the person can: in a window this wide it stands
        // beside the page, shown or not, and the page is the window's less the list.)
        ask(window, |app, _| app.side_pane.set_collapsed(true));
        for (page, what, shows) in probes {
            // (Folded, every page has the same gutters.)
            let width = page + 2.0 * olo_kit::metrics::SPACING;
            let (nodes, folded) = drawn_sized(window, width, height, |_| true);
            assert!(folded, "the tabs aren't folded with the page {page} wide: the language's names, and the counts, fold them no wider");
            let alone = ask(window, move |app, _| !matches!(app.side_pane.panes(width, crate::REST_MIN), olo_kit::widgets::Panes::Both(_)));
            assert!(alone, "the agents' list is beside a page {page} wide: it isn't the window's width less its sides");
            if !shows(&nodes) {
                let (size, insets) = ask(window, |app, cx| (cx.viewport_size(), app.page_insets()));
                let said: Vec<String> = nodes.iter().map(|n| format!("{} {:?} {:.0},{:.0} {:.0}×{:.0}", n.role, n.name.as_deref().unwrap_or(""), n.x, n.y, n.width, n.height)).collect();
                panic!("folded, a page {page} wide doesn't show {what} (the window {size:?}, insets {insets}):\n{}", said.join("\n"));
            }
        }
    }

    /// Whether this is `test` (its path, as `--exact` takes it) run again alone, in a
    /// process of its own in `language` (`$OLO_LANGUAGE`, as the headless program starts):
    /// where it isn't, it is run so, and this asserts it passed there. (The language is the
    /// whole process's, and the other tests read English.)
    pub(crate) fn alone_in(language: &str, test: &str) -> bool {
        alone_with(language, test, |_| ())
    }

    /// Starts one copy per language. Each child reads its own language at startup.
    pub(crate) fn alone_in_each(languages: &[&str], test: &str) -> Option<String> {
        for language in languages {
            if alone_in(language, test) {
                let selected = std::env::var("OLO_LANGUAGE").unwrap();
                assert!(languages.contains(&selected.as_str()));
                return Some(selected);
            }
        }
        None
    }

    /// [`alone_in`], its process set up by `with` first (an environment of its own).
    pub(crate) fn alone_with(language: &str, test: &str, with: impl FnOnce(&mut tokio::process::Command)) -> bool {
        let invocation = crate::test_invocation::Invocation { marker: "OLO_ARMADA_TEST_ALONE", test, args: &["--exact", test, "--nocapture", "--test-threads", "1"] };
        if invocation.is_child() {
            return true;
        }
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child.env("OLO_LANGUAGE", language);
        with(&mut child);
        invocation.prepare(child.as_std_mut());
        let out = test_output(&mut child).unwrap_or_else(|e| panic!("{test}, in {language}: {e}"));
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && said.contains("1 passed"), "in {language}: {said}");
        false
    }

    /// Drain both pipes while the test runs. If the timeout drops the
    /// future, kill the child before returning to the caller.
    pub(crate) fn test_output(command: &mut tokio::process::Command) -> std::io::Result<std::process::Output> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let guard = olo_kit::lint::HANG_GUARD;
        runtime
            .block_on(async { tokio::time::timeout(guard, command.kill_on_drop(true).output()).await })
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, format!("the test did not finish in {guard:?}")))?
    }

    /// Run the case once with compositor decorations and once where Armada
    /// draws its own title bar. Each child has its own desktop name.
    pub(crate) fn both_desktops(test: &str) -> Option<bool> {
        for desktop in ["KDE", "GNOME"] {
            if alone_with("en", test, |child| {
                child.env_remove("OLO_SOCKET").env_remove("OLO_ARMADA_CSD").env("XDG_CURRENT_DESKTOP", desktop);
            }) {
                let csd = cfg!(target_os = "linux") && std::env::var("XDG_CURRENT_DESKTOP").as_deref() == Ok("GNOME");
                assert_eq!(crate::is_standalone_csd_env(), csd);
                return Some(csd);
            }
        }
        None
    }

    /// Check the title bar's close button separately from the dialog's actions.
    #[track_caller]
    pub(crate) fn dialog_buttons<V: View>(window: &WindowHandle<V>, csd: bool) -> Vec<String> {
        // A fitted dialog holds its first frame until the display answers the resize.
        olo_kit::lint::settle(window);
        let nodes = olo_kit::lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
        let mut buttons = nodes.into_iter().filter(|n| n.role == "Button");
        if csd {
            let close = buttons.next().expect("the title bar has a close button");
            assert_eq!(close.name.as_deref(), Some("×"));
            assert!(close.enabled && !close.offscreen && close.y >= 0.0 && close.y + close.height <= crate::CSD_BAR_HEIGHT + 0.5);
        }
        buttons.map(|n| n.name.expect("a named button")).collect()
    }

    /// Each column's title and width in what is drawn, left to right, in whole points.
    pub(crate) fn columns(nodes: &[olo_kit_base::commands::UiNode]) -> Vec<(String, i32)> {
        nodes.iter().filter(|n| n.role == "ColumnHeader").map(|n| (n.name.clone().unwrap_or_default(), n.width.round() as i32)).collect()
    }

    /// `key` pressed in `window` ("enter", "escape"), as a person presses it, and what it
    /// did drawn.
    pub(crate) fn press_key<V: View>(window: &WindowHandle<V>, key: &'static str) {
        ask(window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).expect("the display thread takes the key");
        ask(window, |_, _| ());
    }

    /// The pop-up field agents call `name` pressed, as a person presses it, and the menu it
    /// opened: none where the window shows no such field, or it opened nothing.
    pub(crate) fn open_field<V: View>(window: &WindowHandle<V>, name: &str) -> Option<olo_kit::Menu> {
        ask(window, |_, _| ());
        let field = olo_kit::lint::nodes(window).into_iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(name))?;
        let at = olo_kit::point(olo_kit::px(field.x + field.width / 2.0), olo_kit::px(field.y + field.height / 2.0));
        ask(window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).expect("the display thread takes the move");
        for down in [true, false] {
            ask(window, move |_, cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(WAIT).expect("the display thread takes the button");
        }
        ask(window, |_, cx| olo_kit::menu::shown(cx))
    }

    /// Chooses `command` in the menu open over `window`, as a press on its row does: whether
    /// it could be chosen. Asked of the window between the view's turns: a field hands its
    /// choice to its view, which takes nothing more while it answers a test (`ask`).
    pub(crate) fn choose<V: View>(window: &WindowHandle<V>, command: &'static str) -> bool {
        olo_kit::lint::drawn(window, move |cx| olo_kit::menu::choose_shown(cx, command))
    }

    /// The count on the closed pop-up field agents call `name`: its figures and what it says
    /// it counts. None where the field shows no count.
    pub(crate) fn field_mark<V: View>(window: &WindowHandle<V>, name: &str) -> Option<(String, String)> {
        ask(window, |_, _| ());
        let nodes = olo_kit::lint::nodes(window);
        let field = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(name)).expect("the field").clone();
        let inside = |n: &&olo_kit_base::commands::UiNode| n.x >= field.x && n.x + n.width <= field.x + field.width && n.y >= field.y && n.y + n.height <= field.y + field.height;
        nodes.iter().filter(|n| n.role == "Status").find(inside).map(|n| (n.value.clone().unwrap_or_default(), n.name.clone().unwrap_or_default()))
    }

    /// A menu's items as a person reads them down it: a check before one that's checked,
    /// "#" before a heading, "-" for a line.
    pub(crate) fn read_menu(menu: &olo_kit::Menu) -> Vec<String> {
        use olo_kit::menu::MenuItem;
        menu.items
            .iter()
            .map(|item| match item {
                MenuItem::Action(a) if a.heading => format!("# {}", a.label),
                MenuItem::Action(a) if a.checked => format!("✓ {}", a.label),
                MenuItem::Action(a) => a.label.to_string(),
                MenuItem::Submenu(m) => format!("{} ▸", m.title),
                MenuItem::Separator => "-".to_owned(),
            })
            .collect()
    }

    /// The buttons in `window`'s alert titled `title` (as agents read it), left to right, as
    /// drawn: each's name and where it is.
    pub(crate) fn alert_buttons<V: View>(window: &WindowHandle<V>, title: &str) -> Vec<olo_kit_base::commands::UiNode> {
        ask(window, |_, _| ());
        let nodes = olo_kit::lint::nodes(window);
        let Some(alert) = nodes.iter().find(|n| n.role == "Alert" && n.name.as_deref() == Some(title)) else {
            panic!("no alert “{title}”: {:?}", nodes.iter().filter(|n| n.role == "Alert").map(|n| n.name.clone()).collect::<Vec<_>>())
        };
        let inside = |n: &&olo_kit_base::commands::UiNode| n.x >= alert.x && n.x + n.width <= alert.x + alert.width + 0.5 && n.y >= alert.y && n.y + n.height <= alert.y + alert.height + 0.5;
        let mut buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button").filter(inside).cloned().collect();
        buttons.sort_by(|a, b| a.x.total_cmp(&b.x));
        buttons
    }

    /// The names of `window`'s alert `title`'s buttons, left to right.
    pub(crate) fn alert_says<V: View>(window: &WindowHandle<V>, title: &str) -> Vec<String> {
        alert_buttons(window, title).into_iter().filter_map(|n| n.name).collect()
    }

    /// Ends a test whose window never comes to what it waits for; no test waits this long.
    pub(crate) const COMES_GUARD: Duration = Duration::from_secs(60);

    /// Waits until `find` finds something in `window`'s nodes and returns it, or None at the
    /// hang guard [`COMES_GUARD`]. Each look runs on the window's looper as a flush ends,
    /// after the window has drawn what it holds, so it reads the window as it is then and
    /// not an older frame. The first look is now, and each next one comes at the window's
    /// next flush, with nothing asked of the window between looks.
    pub(crate) fn drawn_until<V: View, R: Send + 'static>(window: &WindowHandle<V>, find: impl Fn(&[olo_kit_base::commands::UiNode]) -> Option<R> + Send + 'static) -> Option<R> {
        after_flush_until(window, move |cx| find(&olo_kit::agent::tree(cx).nodes))
    }

    /// Check the view or its controls at each flush until the window shows
    /// what the test asked for.
    pub(crate) fn after_flush_until<V: View, R: Send + 'static>(window: &WindowHandle<V>, find: impl Fn(&mut olo_kit::WindowCx) -> Option<R> + Send + 'static) -> Option<R> {
        let (found, comes) = mpsc::channel();
        window.with(move |cx| cx.flush_then(move |cx| look(cx, find, found)));
        comes.recv_timeout(COMES_GUARD).ok()
    }

    /// One look of [`drawn_until`]'s: sends what `find` finds, or looks again at the window's
    /// next flush. (It waits with `after_flush`: run from a flush's callbacks, `flush_then`
    /// would flush and look again at once.)
    fn look<R: Send + 'static>(cx: &mut olo_kit::WindowCx, find: impl Fn(&mut olo_kit::WindowCx) -> Option<R> + Send + 'static, found: mpsc::Sender<R>) {
        match find(cx) {
            Some(it) => {
                let _ = found.send(it);
            }
            None => cx.after_flush(move |cx| look(cx, find, found)),
        }
    }

    /// Runs `f` on the window's looper and returns its result once every call to the host
    /// that `f` started has ended ([`watched`], then [`ended`]). By then the host has heard
    /// everything it was asked, and the test's list of its requests holds them all.
    pub(crate) fn calls_of<R: Send + 'static>(window: &WindowHandle<crate::ArmadaApp>, f: impl FnOnce(&mut crate::ArmadaApp, &mut Cx<crate::ArmadaApp>) -> R + Send + 'static) -> R {
        let (made, calls) = watched(window, f);
        ended(&calls);
        made
    }

    /// Runs `f` on the window's looper and returns its result with the watch on the calls to
    /// the host that `f` starts (`ArmadaApp::turn_calls`). Each read of the host holds the
    /// watch until the read ends, and each accent colour asked holds it until the window has
    /// taken the host's answer.
    pub(crate) fn watched<R: Send + 'static>(window: &WindowHandle<crate::ArmadaApp>, f: impl FnOnce(&mut crate::ArmadaApp, &mut Cx<crate::ArmadaApp>) -> R + Send + 'static) -> (R, mpsc::Receiver<()>) {
        ask(window, move |app, cx| {
            let (watch, calls) = mpsc::channel();
            app.turn_calls = Some(watch);
            let made = f(app, cx);
            app.turn_calls = None;
            (made, calls)
        })
    }

    /// Waits, under the hang guard, for the calls that `calls` watches ([`watched`]) to end.
    pub(crate) fn ended(calls: &mpsc::Receiver<()>) {
        assert_eq!(calls.recv_timeout(COMES_GUARD), Err(mpsc::RecvTimeoutError::Disconnected), "a call to the host the turn started never ended");
    }

    /// Start watching before a key or click. Its command can run on a
    /// later turn than the one that sent it to the display.
    pub(crate) fn watch_calls(window: &WindowHandle<crate::ArmadaApp>) -> impl FnOnce() + '_ {
        let (watch, calls) = mpsc::channel();
        ask(window, move |app, _| assert!(app.turn_calls.replace(watch).is_none()));
        move || {
            ask(window, |app, _| app.turn_calls = None);
            ended(&calls);
        }
    }

    /// Wait for the host to receive a matching request, then include any
    /// others already received. Unrelated traffic cannot extend the deadline.
    pub(crate) fn requested<R>(asked: &mpsc::Receiver<Request>, what: &str, take: impl Fn(Request) -> Option<R>) -> Vec<R> {
        let end = std::time::Instant::now() + WAIT;
        let first = loop {
            let left = end.checked_duration_since(std::time::Instant::now()).unwrap_or_else(|| panic!("waiting for {what}"));
            let request = asked.recv_timeout(left).unwrap_or_else(|e| panic!("waiting for {what}: {e}"));
            if let Some(first) = take(request) {
                break first;
            }
        };
        std::iter::once(first).chain(asked.try_iter().filter_map(take)).collect()
    }

    /// Read a result after the app has processed a worker's reply.
    pub(crate) fn comes<R: Send + 'static>(window: &WindowHandle<crate::ArmadaApp>, read: impl Fn(&crate::ArmadaApp) -> Option<R> + Send + 'static) -> Option<R> {
        after_flush_until(window, move |cx| cx.update_main_view(|app: &mut crate::ArmadaApp, _| read(app)).flatten())
    }
}
