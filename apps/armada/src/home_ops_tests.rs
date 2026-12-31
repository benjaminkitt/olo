//! A File Manager's changes, asked in its window of a daemon that is really there: what
//! the person has on the host's disk and on this computer's after each.

use std::collections::VecDeque;
use std::io::{BufRead as _, Write as _};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::os::unix::net::UnixListener;
use std::sync::mpsc;

use olo_armada_proto::folders as fo;
use olo_folder_view::{FolderAsk, IncomingFiles};
use olo_kit::{View as _, WindowHandle};
use olo_kit_base::promise::{self, Offer};

use super::*;
use crate::projects::test_host::ask;
use crate::test_dir::TestDir;
use crate::tree_rows::{armada_path, comes_listed, comes_named, connect_files, files_window};

/// What passes between the app and a host: from the app (true) or to it, a message whole or
/// some of a file's bytes, before it goes on, as the tap leaves it. False, and the connection
/// ends there.
pub(crate) type Tap = Arc<dyn Fn(bool, &mut Vec<u8>) -> bool + Send + Sync>;

/// What the two ways of a connection have said of the files whose bytes come in it.
#[derive(Default)]
struct Files {
    /// The app asked for one file, whose size the host's first answer says.
    get: bool,
    /// An upload's, each by the item it is of and its size, and the items the host takes.
    offered: Vec<(u64, u64)>,
    taken: Vec<u64>,
    /// The sizes of those still to come, once the host is ready for them, and of the first,
    /// which comes after no line of the app's.
    coming: VecDeque<u64>,
    first: u64,
}

impl Files {
    /// How many bytes of a file come next the same way, after this line.
    fn after(&mut self, from_app: bool, line: &[u8]) -> u64 {
        // (The first line has a word before its JSON.)
        let json = line.iter().position(|&b| b == b'{').map_or(&[][..], |at| &line[at..]);
        let Ok(said) = serde_json::from_slice::<serde_json::Value>(json) else { return 0 };
        let number = |of: &str| said[of].as_u64().unwrap_or_default();
        match (from_app, said["upload"].as_str(), said["take"].as_str()) {
            (true, None, None) => self.get |= holds(line, "\"home_get\""),
            (true, Some("entry"), _) if said["kind"] == "file" => self.offered.push((number("root"), number("size"))),
            (true, Some("digest"), _) => return self.coming.pop_front().unwrap_or_default(),
            (false, Some("take"), _) => self.taken.push(number("root")),
            (false, Some("ready"), _) => {
                self.coming = self.offered.iter().filter(|(root, _)| self.taken.contains(root)).map(|(_, size)| *size).collect();
                self.first = self.coming.pop_front().unwrap_or_default();
            }
            (false, _, Some("file")) => return number("size"),
            (false, None, None) if std::mem::take(&mut self.get) => return number("size"),
            _ => {}
        }
        0
    }
}

/// Ends a test that would wait for ever.
pub(crate) const HANG_GUARD: Duration = Duration::from_secs(75);

/// A host with a daemon of its own, its home on this disk.
pub(crate) struct Host {
    pub(crate) home: PathBuf,
    sock: PathBuf,
}

impl Host {
    pub(crate) fn start(dir: &Path, tap: Tap) -> Host {
        let (home, sock, run) = (dir.join("home"), dir.join("d.sock"), dir.join("run"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(&run).unwrap();
        let engine = olo_armada_core::ArmadaEngine::open_in(dir.join("state"), dir.join("engine.sock"), home.clone(), "sam".into(), run).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for app in listener.incoming().flatten() {
                let (near, far) = UnixStream::pair().unwrap();
                let engine = engine.clone();
                std::thread::spawn(move || olo_armada_core::endpoints::serve_rpc(&engine, far, olo_armada_proto::Principal::Operator, true));
                let files = Arc::new(Mutex::new(Files::default()));
                for (from_app, from, mut to) in [(true, app.try_clone().unwrap(), near.try_clone().unwrap()), (false, near, app)] {
                    let (tap, files) = (tap.clone(), files.clone());
                    std::thread::spawn(move || {
                        let (mut reader, mut bytes) = (std::io::BufReader::with_capacity(64 * 1024, from), 0);
                        loop {
                            // (A message waits for the end of its line. A file's bytes, as many as
                            // were said to come, don't, whatever is in them.)
                            let mut passing = Vec::new();
                            if reader.fill_buf().is_ok_and(|come| !come.is_empty()) && from_app && bytes == 0 {
                                bytes = std::mem::take(&mut files.lock().unwrap().first);
                            }
                            let read = if bytes > 0 {
                                reader.fill_buf().map(|come| passing.extend_from_slice(&come[..come.len().min(bytes as usize)]))
                            } else {
                                reader.read_until(b'\n', &mut passing).map(drop)
                            };
                            if read.is_err() || passing.is_empty() {
                                break;
                            }
                            if bytes > 0 {
                                reader.consume(passing.len());
                                bytes -= passing.len() as u64;
                            } else {
                                bytes = files.lock().unwrap().after(from_app, &passing);
                            }
                            if !tap(from_app, &mut passing) || to.write_all(&passing).is_err() {
                                let _ = reader.get_ref().shutdown(Shutdown::Both);
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Write);
                    });
                }
            }
        });
        Host { home, sock }
    }

    fn quiet(dir: &Path) -> Host {
        Host::start(dir, Arc::new(|_, _| true))
    }

    fn put(&self, path: &str, text: &str) {
        put(&self.home.join(path), text);
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.home.join(path)).ok()
    }

    /// The names in its home, but for what the daemon keeps there itself.
    fn items(&self) -> Vec<String> {
        names(&self.home).into_iter().filter(|name| !name.starts_with('.') && name != "tmp").collect()
    }

    /// The names in its Trash.
    fn trashed(&self) -> Vec<String> {
        names(&self.home.join(olo_armada_proto::folders::TRASH_FILES))
    }
}

pub(crate) fn holds(bytes: &[u8], word: &str) -> bool {
    bytes.windows(word.len()).any(|w| w == word.as_bytes())
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// The names in this computer's Trash (this test's own).
fn trashed_here() -> Vec<String> {
    names(&olo_files::trash::trash_files())
}

/// Whether this is `test` in a process of its own, whose Trash and runtime folder are its
/// own too. (The Trash on the disk the test's files are on: nothing is moved to it from
/// another. The runtime folder where a socket's path fits.)
fn alone(test: &str) -> bool {
    alone_in("en", test)
}

fn alone_in(language: &str, test: &str) -> bool {
    // Keep the promise socket under the builder's TMPDIR even with a 50-byte path.
    let run = TestDir::make("p.", "ops.", 107 - "/olo-promise/4194304-0123456789abcdef.sock".len(), None);
    let data = TestDir::new("ops-data");
    crate::projects::test_host::alone_with(language, &format!("home_ops::tests::{test}"), |child| {
        child.env("XDG_RUNTIME_DIR", &*run).env("XDG_DATA_HOME", &*data);
    })
}

/// `window` connected to `host` as host `id`, its daemon as new as this app.
fn connect(window: &WindowHandle<ArmadaApp>, id: &'static str, host: &Host) {
    connect_files(window, id, host.sock.clone(), true);
    let home = host.home.to_str().unwrap().to_owned();
    ask(window, move |app, cx| {
        let status = app.status.as_mut().unwrap();
        (status.home, status.home_changes, status.home_upload) = (home, true, true);
        cx.invalidate();
    });
}

/// A File Manager of `host`'s home, which holds `shown`.
pub(crate) fn file_manager(id: &'static str, host: &Host, shown: &str) -> (WindowHandle<ArmadaApp>, u64) {
    let window = files_window();
    connect(&window, id, host);
    ask(&window, |app, cx| {
        app.active_tree = Some("t".into());
        app.message(Msg::NewFileManager, cx);
    });
    assert!(comes_listed(&window, shown), "no File Manager shown");
    let win = ask(&window, |app, _| app.shown_file_manager().unwrap().id);
    (window, win)
}

/// Every change and upload of `window`'s run to its end, each conflict answered `choice`.
fn settle(window: &WindowHandle<ArmadaApp>, choice: Choice) {
    olo_kit::lint::until_drawn(window, "the changes to end", move |app, cx| {
        let asked: Vec<u64> = app.home_ops.iter().filter(|op| matches!(op.phase, Phase::Conflict)).map(|op| op.id).collect();
        for id in asked {
            app.message(Msg::HomeOp(Told::Choice(id, choice)), cx);
        }
        app.home_ops.is_empty() && app.home_uploads.is_empty()
    });
}

fn job(window: &WindowHandle<ArmadaApp>, win: u64, kind: JobKind, items: &[PathBuf], dest: Option<PathBuf>) {
    let items = items.to_vec();
    ask(window, move |app, cx| {
        app.file_manager_job(win, kind, items, dest, cx);
    });
}

/// What the alert whose title begins with `title` shows, once it is up and drawn.
fn question(window: &WindowHandle<ArmadaApp>, title: &'static str) -> Vec<olo_kit_base::commands::UiNode> {
    loop {
        // The alert opens on the parent window's looper. Count before asking so we
        // also see a window that opens between the query and the next flush.
        let before = olo_kit::window_count();
        let mut shown = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
            if cx.window_title().starts_with(title) {
                cx.flush_then(move |cx| {
                    let _ = reply.send(olo_kit::agent::tree(cx).nodes);
                });
            }
        });
        if let Some(nodes) = shown.pop() {
            assert!(nodes.iter().any(|n| n.role == "Button"), "“{title}” has no buttons");
            return nodes;
        }
        olo_kit::lint::until_drawn(window, title, move |_, _| olo_kit::window_count() != before);
    }
}

/// Button `name` of the alert `title` begins the title of, which shows `asked`, pressed.
fn press(title: &'static str, asked: &[olo_kit_base::commands::UiNode], name: &str) {
    let button = asked.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).expect("its button");
    let at = olo_kit::point(olo_kit::px(button.x + button.width / 2.0), olo_kit::px(button.y + button.height / 2.0));
    olo_kit::ask_windows(HANG_GUARD, move |cx| cx.window_title().starts_with(title).then(|| cx.headless_click(at)));
}

/// Empty Trash asked in `window` and confirmed, and `host`'s Trash empty since: what the
/// question showed.
fn empty_trash(window: &WindowHandle<ArmadaApp>, host: &Host) -> Vec<olo_kit_base::commands::UiNode> {
    ask(window, |app, cx| app.command("files:empty-trash", cx));
    let asked = question(window, "Empty the Trash");
    // This test runs alone. Even if the change ends before the next draw, it
    // took an operation number when the app received the answer.
    let next = NEXT.load(Ordering::Relaxed);
    press("Empty the Trash", &asked, "Empty Trash");
    olo_kit::lint::until_drawn(window, "Empty Trash to start", move |_, _| NEXT.load(Ordering::Relaxed) != next);
    settle(window, Choice::Stop);
    assert!(host.trashed().is_empty(), "items were left");
    asked
}

/// Edit ▸ Undo (or Redo) in `window`, run to its end.
fn undo(window: &WindowHandle<ArmadaApp>, redo: bool) {
    ask(window, move |app, cx| app.host_undo_redo(redo, cx));
    settle(window, Choice::Stop);
}

fn next_undo(window: &WindowHandle<ArmadaApp>) -> Option<String> {
    ask(window, |app, _| app.host_undo_names().0)
}

/// What Cut puts on the clipboard for `names` (paths from home) of `host` (host `id`), each as
/// a row shows it now.
fn cut_clip(id: &str, host: &Host, names: &[&str]) -> olo_kit_base::clipboard::Clip {
    let row = |name: &&str| {
        let (path, at) = (armada_path(id, &format!("~/{name}")), host.home.join(name));
        let item = std::fs::symlink_metadata(&at).unwrap();
        olo_folder_view::Entry { path, ident: Some((item.dev(), item.ino())), ..olo_folder_view::fs::entry(&at).unwrap() }
    };
    let rows: Vec<_> = names.iter().map(row).collect();
    let paths: Vec<_> = rows.iter().map(|row| row.path.clone()).collect();
    olo_folder_view::holder().clip_of(&paths, Some(&rows)).expect("a clip of the items")
}

/// The promise among `types`.
fn promise_in<T: AsRef<[u8]>>(types: &[(String, T)]) -> Offer {
    let (_, bytes) = types.iter().find(|(mime, _)| mime == promise::MIME).expect("a promise of the items");
    Offer::read(bytes.as_ref()).expect("the promise reads back")
}

/// What Cut (or a drag) of `names` offers other apps.
fn offered(id: &str, host: &Host, names: &[&str], cut: bool) -> Offer {
    if cut {
        return promise_in(&cut_clip(id, host, names));
    }
    let paths: Vec<_> = names.iter().map(|name| armada_path(id, &format!("~/{name}"))).collect();
    promise_in(&olo_folder_view::holder().drag_extra(&paths))
}

/// What is on the clipboard, this program having put it there.
fn on_clipboard() -> olo_kit::ClipboardItem {
    let (tell, found) = mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| drop(tell.send(item)));
    found.recv_timeout(HANG_GUARD).unwrap().expect("nothing is on the clipboard")
}

/// The forms of `item` that are data.
fn forms(item: &olo_kit::ClipboardItem) -> Vec<(String, Arc<[u8]>)> {
    let data = |entry: &olo_kit::ClipboardEntry| match entry {
        olo_kit::ClipboardEntry::Data(form) => Some((form.mime.clone(), form.bytes.clone())),
        _ => None,
    };
    item.entries().iter().filter_map(data).collect()
}

/// A Cut of a file on this computer's own host, pasted back into the folder it is in and
/// told to replace what is there: the file is still there, and neither Trash holds it.
/// (Fault: the original was replaced by its copy, then the copy moved to the Trash.)
#[test]
fn a_cut_pasted_over_itself_leaves_the_file_where_it_is() {
    if !alone("a_cut_pasted_over_itself_leaves_the_file_where_it_is") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("docs/a.txt", "the only copy");
    let (window, _) = file_manager("ops-itself", &host, "docs");
    let offer = offered("ops-itself", &host, &["docs/a.txt"], true);
    assert_eq!(promise::claim(&offer, &host.home.join("docs")), Ok(()));
    olo_kit::lint::until_drawn(&window, "the paste to begin", |app, _| !app.home_ops.is_empty());
    settle(&window, Choice::Replace);
    let said = ask(&window, |app, _| app.toast.clone());
    window.close();
    assert_eq!(said, None, "the paste didn’t end quietly");
    assert_eq!(host.read("docs/a.txt").as_deref(), Some("the only copy"));
    assert_eq!((names(&host.home.join("docs")), host.trashed(), trashed_here()), (vec!["a.txt".to_owned()], vec![], vec![]));
}

/// Files cut on this computer and pasted on a host: those that changed after they were read
/// (one replaced, a folder with a file added) stay here and are named, and the one that
/// didn't goes to the Trash. (Fault: all of them went, by their paths.)
#[test]
fn a_cut_from_here_keeps_what_changed_since_it_was_read() {
    if !alone("a_cut_from_here_keeps_what_changed_since_it_was_read") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let here = dir.join("here");
    put(&here.join("a.txt"), "as it was");
    put(&here.join("b.txt"), "unchanged");
    put(&here.join("trip/one"), "one");
    // (As the host says it has every byte: before the app may let anything go.)
    let changing = here.clone();
    let host = Host::start(
        &dir,
        Arc::new(move |from_app, bytes| {
            if !from_app && holds(bytes, "\"prepared\"") {
                put(&changing.join("a.new"), "written since");
                std::fs::rename(changing.join("a.new"), changing.join("a.txt")).unwrap();
                put(&changing.join("trip/two"), "two");
            }
            true
        }),
    );
    host.put("inbox/keep", "");
    let (window, win) = file_manager("ops-cut-here", &host, "inbox");
    let cut = ["a.txt", "b.txt", "trip"].map(|name| here.join(name)).to_vec();
    let inbox = armada_path("ops-cut-here", "~/inbox");
    ask(&window, move |app, cx| app.upload_incoming(win, inbox.clone(), inbox, IncomingFiles::Cut(cut), cx));
    assert!(comes_named(&window, "Uploaded, but these couldn’t be moved to the Trash here: a.txt, trip"), "what stayed wasn’t said; the Trash has {:?}", trashed_here());
    window.close();
    assert_eq!((names(&here), names(&here.join("trip"))), (vec!["a.txt".to_owned(), "trip".into()], vec!["one".to_owned(), "two".into()]));
    assert_eq!(std::fs::read_to_string(here.join("a.txt")).unwrap(), "written since");
    assert_eq!(trashed_here(), ["b.txt"]);
    assert_eq!((host.read("inbox/a.txt").as_deref(), host.read("inbox/trip/one").as_deref()), (Some("as it was"), Some("one")));
}

/// `names` (paths from `host`'s home) cut in a File Manager there and pasted into `into`
/// here: its window, the paste begun.
fn cut_out(id: &'static str, host: &Host, names: &[&str], into: &Path) -> WindowHandle<ArmadaApp> {
    // (The list has the newest first: the last one made is in sight.)
    let (window, _) = file_manager(id, host, names.last().unwrap().split('/').next().unwrap());
    std::fs::create_dir_all(into).unwrap();
    let offer = offered(id, host, names, true);
    assert_eq!(promise::claim(&offer, into), Ok(()));
    window
}

/// Items cut on a host and pasted here. The originals that changed after they were sent (one
/// replaced, a folder with a file added) stay there and are named, and the others go to the
/// host's Trash, where Undo takes them from. Stopped partway, those not reached are named.
/// With the connection gone as they move, it says that some may still be there. The desktop
/// isn't told that anything couldn't be copied: it all was. (Faults: all of them went, by
/// their paths; one that couldn't go was said to be a failed copy, or wasn't said.)
#[test]
fn a_cut_says_which_originals_stay_on_their_host() {
    if !alone("a_cut_says_which_originals_stay_on_their_host") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let quiet = |window: &WindowHandle<ArmadaApp>| ask(window, |app, _| app.arrivals.said.pop());

    let (at, changing) = (dir.join("a"), dir.join("a/home"));
    let host = Host::start(
        &at,
        Arc::new(move |from_app, bytes| {
            if from_app && holds(bytes, "\"let_go\"") {
                put(&changing.join("a.new"), "written since");
                std::fs::rename(changing.join("a.new"), changing.join("a.txt")).unwrap();
                put(&changing.join("trip/two"), "two");
            }
            true
        }),
    );
    for (path, text) in [("a.txt", "as it was"), ("b.txt", "unchanged"), ("trip/one", "one")] {
        host.put(path, text);
    }
    let window = cut_out("ops-cut-there", &host, &["a.txt", "b.txt", "trip"], &at.join("here"));
    let said = "Some originals stay on the host: a.txt, trip. The others are in its Trash. “a.txt” isn’t the item it was, so it was left as it is.";
    assert!(comes_named(&window, said), "what stayed wasn’t said; the host’s Trash has {:?}", host.trashed());
    assert_eq!((names(&at.join("here")), host.trashed(), quiet(&window)), (vec!["a.txt".to_owned(), "b.txt".into(), "trip".into()], vec!["b.txt".to_owned()], None));
    assert_eq!((host.read("a.txt").as_deref(), names(&host.home.join("trip"))), (Some("written since"), vec!["one".to_owned(), "two".into()]));
    undo(&window, false);
    assert_eq!((host.read("b.txt").as_deref(), host.trashed(), names(&at.join("here")).len()), (Some("unchanged"), vec![], 3), "after Undo");
    window.close();

    // (More than the host is asked for at a time, and Stop as it moves the first of them.)
    let at = dir.join("b");
    let (moving, begun) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (moving, wait) = (Mutex::new(moving), Mutex::new(wait));
    let host = Host::start(
        &at,
        Arc::new(move |from_app, bytes| {
            if from_app && holds(bytes, "\"let_go\"") {
                moving.lock().unwrap().send(()).unwrap();
                wait.lock().unwrap().recv_timeout(HANG_GUARD).unwrap();
            }
            true
        }),
    );
    let many: Vec<String> = (10..80).map(|n| format!("f{n}.txt")).collect();
    for name in &many {
        host.put(name, name);
    }
    let window = cut_out("ops-cut-stopped", &host, &many.iter().map(String::as_str).collect::<Vec<_>>(), &at.join("here"));
    begun.recv_timeout(HANG_GUARD).expect("the originals never moved");
    ask(&window, |app, cx| {
        let op = app.home_ops[0].id;
        app.message(Msg::HomeOp(Told::Stop(op)), cx);
    });
    go.send(()).unwrap();
    assert!(
        comes_named(&window, "Some originals stay on the host: f74.txt, f75.txt, f76.txt, f77.txt and 2 more. The others are in its Trash."),
        "what stayed wasn’t said; the host’s Trash has {:?}",
        host.trashed()
    );
    assert_eq!((host.trashed(), names(&at.join("here")), quiet(&window)), (many[..64].to_vec(), many.clone(), None));
    window.close();

    let at = dir.join("c");
    let host = Host::start(&at, Arc::new(|from_app, bytes| from_app || !holds(bytes, "\"went\"")));
    host.put("a.txt", "a");
    let window = cut_out("ops-cut-lost", &host, &["a.txt"], &at.join("here"));
    let said = "Copied, but the connection ended while the host moved the originals to its Trash. Some may still be in the folder.";
    assert!(comes_named(&window, said), "that it isn’t known wasn’t said");
    assert_eq!((names(&at.join("here")), quiet(&window)), (vec!["a.txt".to_owned()], None));
    window.close();
}

/// Items cut on a host and pasted here whose originals changed as they went to the host's
/// Trash and couldn't go back: the person is told on the desktop too that the newer ones are
/// there, before they empty it. One such item has left its place, so the Cut is used up. Of
/// several, those in the Trash come first, then what stayed and its own reason, and Undo puts
/// back what went as it was sent. (Fault: the item was said to be left as it was, or nothing
/// of it was, and the Cut could be pasted again.)
#[test]
fn a_cut_says_which_originals_are_newer_in_the_hosts_trash() {
    if !alone("a_cut_says_which_originals_are_newer_in_the_hosts_trash") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    // (What a host says that couldn't put root `newer` back where it was. It is in its Trash.)
    let left = |newer: usize| {
        move |line: &str| {
            use olo_armada_proto::files::home_take::{LEFT_IN_TRASH, Reply};
            match serde_json::from_str(line) {
                Ok(Reply::Went { root, .. }) if root == newer => serde_json::to_string(&Reply::Stayed { root, code: LEFT_IN_TRASH.into(), error: "“b.txt” is in the Trash already.".into() }).unwrap(),
                _ => line.to_owned(),
            }
        }
    };
    let host_with = |at: PathBuf, newer: usize, replaced: Option<&'static str>| {
        let home = at.join("home");
        Host::start(
            &at,
            Arc::new(move |from_app, bytes| {
                if let Some(name) = replaced.filter(|_| from_app && holds(bytes, "\"let_go\"")) {
                    put(&home.join("new"), "written since");
                    std::fs::rename(home.join("new"), home.join(name)).unwrap();
                }
                if !from_app && holds(bytes, "\"went\"") {
                    let said: Vec<String> = std::str::from_utf8(bytes).unwrap().split('\n').map(left(newer)).collect();
                    *bytes = said.join("\n").into_bytes();
                }
                true
            }),
        )
    };
    let said = |window: &WindowHandle<ArmadaApp>| ask(window, |app, _| (app.toast.clone(), app.arrivals.said.clone()));

    let host = host_with(dir.join("a"), 0, None);
    host.put("b.txt", "newer");
    let here = dir.join("a/here");
    std::fs::create_dir(&here).unwrap();
    let (window, _) = file_manager("ops-newer", &host, "b.txt");
    let offer = offered("ops-newer", &host, &["b.txt"], true);
    assert_eq!(promise::claim(&offer, &here), Ok(()));
    let sentence = "“b.txt” changed on the host after it was copied. The newer version is in the host’s Trash.";
    assert!(comes_named(&window, sentence), "it wasn’t said");
    assert_eq!(said(&window), (Some((sentence.to_owned(), true)), vec![("b.txt".to_owned(), sentence.to_owned())]));
    assert_eq!((promise::claim(&offer, &here), names(&here), host.trashed()), (Err(promise::Unkept::Gone), vec!["b.txt".to_owned()], vec!["b.txt".to_owned()]));
    assert_eq!(next_undo(&window), None, "nothing went as it was sent");
    window.close();

    let host = host_with(dir.join("b"), 1, Some("a.txt"));
    for name in ["a.txt", "b.txt", "c.txt"] {
        host.put(name, name);
    }
    let window = cut_out("ops-newer-some", &host, &["a.txt", "b.txt", "c.txt"], &dir.join("b/here"));
    let line = [sentence, "Some originals stay on the host: a.txt. The others are in its Trash.", "“a.txt” isn’t the item it was, so it was left as it is."].join(" ");
    assert!(comes_named(&window, &line), "{:?}", said(&window));
    assert_eq!(said(&window), (Some((line, true)), vec![("b.txt".to_owned(), sentence.to_owned())]));
    assert_eq!((host.items(), host.trashed()), (vec!["a.txt".to_owned()], vec!["b.txt".to_owned(), "c.txt".into()]));
    undo(&window, false);
    window.close();
    assert_eq!((host.items(), host.trashed()), (vec!["a.txt".to_owned(), "c.txt".into()], vec!["b.txt".to_owned()]), "after Undo");
}

/// A download whose host is long in listing what is to come has its row, and Escape ends it
/// at once, nothing made here. (Fault: nothing showed till the first file came, and Stop
/// waited for the host.)
#[test]
fn a_download_still_being_listed_can_be_stopped() {
    if !alone("a_download_still_being_listed_can_be_stopped") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let host = Host::start(
        &dir,
        Arc::new(move |from_app, bytes| {
            if from_app && holds(bytes, "\"end_items\"") {
                let _ = wait.lock().unwrap().recv_timeout(HANG_GUARD);
            }
            true
        }),
    );
    host.put("trip/one", "one");
    let id = "ops-listing";
    let (window, _) = file_manager(id, &host, "trip");
    let into = dir.join("here");
    std::fs::create_dir(&into).unwrap();
    assert_eq!(promise::claim(&offered(id, &host, &["trip"], false), &into), Ok(()));
    assert!(comes_named(&window, "Downloading"), "a download being listed shows nothing");
    ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(HANG_GUARD).expect("the display thread takes the key");
    assert!(comes_named(&window, "Stopped."), "it wasn’t stopped");
    assert!(ask(&window, |app, _| app.home_ops.is_empty()), "it is still at it");
    drop(go);
    window.close();
    assert_eq!(names(&into), Vec::<String>::new());
}

// Only the three batch tests opt in, each in its own process. The workers
// that send the requests run on other threads.
static SMALL_BATCHES: AtomicBool = AtomicBool::new(false);
pub(crate) const SKIP_ROOTS: usize = 8;
pub(crate) const TRASH_BYTES: usize = 16 * 1024;

pub(crate) fn batch_limit(wire: usize, fixture: usize) -> usize {
    if SMALL_BATCHES.load(Ordering::Relaxed) { fixture.min(wire) } else { wire }
}

/// A Cut still copies the last file after several batches of conflicts.
#[test]
fn thousands_of_items_skipped_leave_the_rest_to_come() {
    use olo_armada_proto::files::home_take as wire;

    if !alone("thousands_of_items_skipped_leave_the_rest_to_come") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (sent, skips) = mpsc::channel();
    let host = Host::start(
        &dir,
        Arc::new(move |from_app, bytes| {
            if from_app && let Ok(wire::Ask::Skip { roots }) = serde_json::from_slice(bytes) {
                sent.send(roots).unwrap();
            }
            true
        }),
    );
    let into = dir.join("here");
    // The original 7,000 conflicts exceeded the host's frame limit.
    // Check that boundary on the wire without building a directory that size.
    assert_eq!(wire::SKIPPED_AT_ONCE, 1_000);
    let frame = |roots| serde_json::to_vec(&wire::Ask::Skip { roots }).unwrap().len() + 1;
    assert!(frame((0..7_000).collect()) > wire::MAX_FRAME);
    assert!(frame(vec![wire::MAX_ITEMS - 1; wire::SKIPPED_AT_ONCE]) <= wire::MAX_FRAME);
    SMALL_BATCHES.store(true, Ordering::Relaxed);
    let mut all: Vec<String> = (0..2 * SKIP_ROOTS + 1).map(|n| format!("f{n:02}")).collect();
    let mut cut = Vec::new();
    for name in &all {
        let path = format!("many/{name}");
        host.put(&path, "theirs");
        put(&into.join(name), "mine");
        cut.push(path);
    }
    cut.push("many/new".into());
    host.put("many/new", "theirs");
    let window = cut_out("ops-skip-many", &host, &cut.iter().map(String::as_str).collect::<Vec<_>>(), &into);
    olo_kit::lint::until_drawn(&window, "the paste to begin", |app, _| !app.home_ops.is_empty());
    settle(&window, Choice::Skip);
    window.close();
    let frames: Vec<_> = skips.try_iter().collect();
    assert_eq!(frames.iter().map(Vec::len).collect::<Vec<_>>(), [SKIP_ROOTS, SKIP_ROOTS, 1]);
    assert!(frames.into_iter().flatten().eq(0..all.len()), "a skipped root was lost or repeated");
    for name in &all {
        assert_eq!(std::fs::read_to_string(into.join(name)).unwrap(), "mine");
        assert_eq!(host.read(&format!("many/{name}")).as_deref(), Some("theirs"));
    }
    all.push("new".into());
    assert_eq!((names(&into), std::fs::read_to_string(into.join("new")).ok().as_deref()), (all, Some("theirs")));
    // A partial Cut leaves all the originals on the host.
    assert_eq!(host.read("many/new").as_deref(), Some("theirs"));
}

/// A host's address edited: what was asked or offered of the old one, a drag's items, a
/// change waiting its turn and an upload waiting for an answer, is never asked of the new,
/// though the host's id is the same; and the old one's Find window and Quick Look are
/// closed. (Faults: all of it went by the id, so the new one's files of those names were
/// taken and put in the Trash; Find and Quick Look showed the new one's by the old one's
/// name.)
#[test]
fn an_edited_address_ends_what_was_asked_of_the_old_one() {
    if !alone("an_edited_address_ends_what_was_asked_of_the_old_one") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let heard = Arc::new(Mutex::new(String::new()));
    let hearing = heard.clone();
    let (old, new) = (
        Host::quiet(&dir.join("a")),
        Host::start(
            &dir.join("b"),
            Arc::new(move |from_app, bytes| {
                if from_app {
                    hearing.lock().unwrap().push_str(&String::from_utf8_lossy(bytes));
                }
                true
            }),
        ),
    );
    for host in [&old, &new] {
        for file in ["a.txt", "b.txt", "to/a.txt"] {
            host.put(file, file);
        }
    }
    let id = "ops-edited";
    let (window, win) = file_manager(id, &old, "a.txt");
    let offer = offered(id, &old, &["a.txt"], false);
    // (The first waits for the person's answer to its conflict, the second behind it.)
    job(&window, win, JobKind::Copy, &[armada_path(id, "~/a.txt")], Some(armada_path(id, "~/to")));
    olo_kit::lint::until_drawn(&window, "the copy to ask", |app, _| app.home_ops.iter().any(|op| matches!(op.phase, Phase::Conflict)));
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/b.txt")], None);
    // (And a file cut here, which the host's of its name keeps waiting.)
    let mine = dir.join("mine/a.txt");
    put(&mine, "mine");
    let (home, up) = (armada_path(id, "~"), mine.clone());
    ask(&window, move |app, cx| {
        app.upload_incoming(win, home.clone(), home, IncomingFiles::Cut(vec![up]), cx);
        app.open_host_find(cx);
        app.shown_file_manager().unwrap().view.update(cx, |view, cx| {
            view.select_paths(&[view.location().join("to")]);
            cx.invalidate();
        });
        cx.after_flush(move |cx| {
            cx.update_main_view(|app: &mut ArmadaApp, cx| app.host_quick_look(win, cx));
        });
    });
    question(&window, "Upload Name Conflicts");
    let shown = |app: &mut ArmadaApp| (app.host_windows.len(), app.look_card().is_some());
    olo_kit::lint::until_drawn(&window, "the folder’s card", move |app, _| shown(app) == (1, true));

    ask(&window, move |app, cx| app.disconnect_host(id, cx));
    olo_kit::lint::until_drawn(&window, "the old host’s windows to close", move |app, cx| {
        cx.invalidate();
        shown(app) == (0, false)
    });
    connect(&window, id, &new);
    settle(&window, Choice::Skip);
    assert!(mine.exists() && old.read("a.txt").as_deref() == Some("a.txt"), "the upload went on");
    assert!(promise::claim(&offer, &dir).is_err(), "the old host’s items were taken from the new one");
    // (A change asked of the new one, after all of that, is made there.)
    job(&window, win, JobKind::Duplicate, &[armada_path(id, "~/a.txt")], None);
    settle(&window, Choice::Stop);
    window.close();
    assert_eq!(new.items(), ["a copy.txt", "a.txt", "b.txt", "to"]);
    let heard = heard.lock().unwrap();
    assert!(!heard.contains("home_take") && !heard.contains("\"ask\":\"trash\""), "the new host was asked for the old one’s: {heard}");
}

/// Files cut on a host whose address is then edited, and pasted in its File Manager: the
/// computer it leads to now has a file of that name too, which stays where it is. (Fault:
/// the clipboard has only the host's id and the path, so the other computer's was moved.)
#[test]
fn a_cut_of_one_computer_never_moves_anothers_file() {
    if !alone("a_cut_of_one_computer_never_moves_anothers_file") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (old, new) = (Host::quiet(&dir.join("a")), Host::quiet(&dir.join("b")));
    for host in [&old, &new] {
        host.put("a.txt", "a");
        host.put("to/b.txt", "b");
    }
    let id = "ops-cut-edited";
    let (window, win) = file_manager(id, &old, "a.txt");
    let cut = armada_path(id, "~/a.txt");
    offered(id, &old, &["a.txt"], true);
    ask(&window, move |app, cx| app.disconnect_host(id, cx));
    connect(&window, id, &new);
    let to = armada_path(id, "~/to");
    ask(&window, move |app, cx| {
        app.file_manager_asked(Some(win), FolderAsk::Incoming { win, from: to.clone(), connection: crate::file_manager::connection_of(&to), dest: to, files: IncomingFiles::Cut(vec![cut]) }, cx)
    });
    settle(&window, Choice::Replace);
    window.close();
    for host in [&old, &new] {
        assert_eq!((host.items(), names(&host.home.join("to"))), (vec!["a.txt".to_owned(), "to".into()], vec!["b.txt".to_owned()]));
    }
}

/// A move that replaced files, undone, done again and undone: the files are each time as
/// they were before it or after it. One that can't be moved again leaves what it would have
/// replaced where it is. (Faults: Redo was refused, the file it replaces being in the way;
/// then it put all of those in the Trash first, and left there the one whose file didn't
/// come.)
#[test]
fn a_move_that_replaced_a_file_is_undone_and_done_again() {
    if !alone("a_move_that_replaced_a_file_is_undone_and_done_again") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("from/a.txt", "new");
    host.put("to/a.txt", "old");
    let id = "ops-redo";
    let (window, win) = file_manager(id, &host, "from");
    let there = || (host.read("from/a.txt"), host.read("to/a.txt"));
    let (before, after) = ((Some("new".to_owned()), Some("old".to_owned())), (None, Some("new".to_owned())));
    job(&window, win, JobKind::Move, &[armada_path(id, "~/from/a.txt")], Some(armada_path(id, "~/to")));
    settle(&window, Choice::Replace);
    assert_eq!(there(), after, "the move");
    for (step, redo) in [("undone", false), ("done again", true), ("undone again", false)] {
        undo(&window, redo);
        assert_eq!(there(), if redo { after.clone() } else { before.clone() }, "{step}");
    }

    host.put("from/b.txt", "new b");
    host.put("to/b.txt", "old b");
    job(&window, win, JobKind::Move, &["a.txt", "b.txt"].map(|name| armada_path(id, &format!("~/from/{name}"))), Some(armada_path(id, "~/to")));
    settle(&window, Choice::Replace);
    undo(&window, false);
    host.put("from/b.new", "another b");
    std::fs::rename(host.home.join("from/b.new"), host.home.join("from/b.txt")).unwrap();
    undo(&window, true);
    let b = || (host.read("from/b.txt"), host.read("to/b.txt"));
    let left = (Some("another b".to_owned()), Some("old b".to_owned()));
    assert_eq!((there(), b()), (after, left.clone()), "one of two done again");
    undo(&window, false);
    assert_eq!((there(), b()), (before, left), "and undone");
    window.close();
}

#[test]
fn a_file_conflict_gets_the_keyboard_and_escape_leaves_both_files_alone() {
    if !alone("a_file_conflict_gets_the_keyboard_and_escape_leaves_both_files_alone") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("note.txt", "new");
    host.put("to/note.txt", "original");
    let id = "ops-keys";
    let (window, win) = file_manager(id, &host, "note.txt");
    for (kind, title) in [(JobKind::Copy, "Copy Name Conflicts"), (JobKind::Move, "Move Name Conflicts")] {
        job(&window, win, kind, &[armada_path(id, "~/note.txt")], Some(armada_path(id, "~/to")));
        question(&window, title);
        let parent = ask(&window, |_, cx| cx.asked_forward());
        let alert = olo_kit::ask_windows(HANG_GUARD, move |cx| cx.window_title().starts_with(title).then(|| cx.asked_forward()));
        assert_eq!(alert.len(), 1);
        assert!(alert[0] > parent, "{title} lost the keyboard to its parent");
        let key = olo_kit::ask_windows(HANG_GUARD, move |cx| cx.window_title().starts_with(title).then(|| cx.headless_key("escape")));
        key.into_iter().next().unwrap().recv_timeout(HANG_GUARD).unwrap();
        olo_kit::lint::until_drawn(&window, "Escape to stop the transfer", |app, _| app.home_ops.is_empty());
        assert_eq!(host.read("note.txt").as_deref(), Some("new"));
        assert_eq!(host.read("to/note.txt").as_deref(), Some("original"));
        assert_eq!(names(&host.home.join("to")), ["note.txt"]);
    }
    window.close();
}

/// Undo asked while another change runs, then stopped before its turn: the step is still
/// there to undo. (Fault: it left the history as it was asked, so nothing could take the
/// change back.)
#[test]
fn an_undo_stopped_before_its_turn_can_be_asked_again() {
    if !alone("an_undo_stopped_before_its_turn_can_be_asked_again") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("a.txt", "a");
    host.put("to/b.txt", "b");
    let id = "ops-undo-queued";
    let (window, win) = file_manager(id, &host, "a.txt");
    let copy = || job(&window, win, JobKind::Copy, &[armada_path(id, "~/a.txt")], Some(armada_path(id, "~/to")));
    copy();
    settle(&window, Choice::Stop);
    assert_eq!(next_undo(&window).as_deref(), Some("Copy"));
    copy();
    olo_kit::lint::until_drawn(&window, "the copy to ask", |app, _| app.home_ops.iter().any(|op| matches!(op.phase, Phase::Conflict)));
    ask(&window, |app, cx| {
        app.host_undo_redo(false, cx);
        let undo = app.home_ops.last().unwrap().id;
        app.message(Msg::HomeOp(Told::Stop(undo)), cx);
    });
    settle(&window, Choice::Skip);
    assert_eq!(next_undo(&window).as_deref(), Some("Copy"));
    undo(&window, false);
    window.close();
    assert_eq!((names(&host.home.join("to")), host.trashed()), (vec!["b.txt".to_owned()], vec!["a.txt".to_owned()]));
}

/// Items cut and pasted on their own host: a second paste while the first waits asks nothing,
/// one stopped with nothing moved can be pasted again, and once they have moved they aren't
/// there to paste, here or in another app. (Faults: the Cut could be used again, on whatever
/// had their old names by then; one stopped at a conflict was used up.)
#[test]
fn a_cut_pasted_on_its_host_is_used_up() {
    if !alone("a_cut_pasted_on_its_host_is_used_up") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("a.txt", "a");
    host.put("to/b.txt", "b");
    let id = "ops-cut-once";
    let (window, win) = file_manager(id, &host, "a.txt");
    let cut = armada_path(id, "~/a.txt");
    let offer = offered(id, &host, &["a.txt"], true);
    let paste = || {
        let (to, cut) = (armada_path(id, "~/to"), cut.clone());
        ask(&window, move |app, cx| {
            app.file_manager_asked(Some(win), FolderAsk::Incoming { win, from: to.clone(), connection: crate::file_manager::connection_of(&to), dest: to, files: IncomingFiles::Cut(vec![cut]) }, cx)
        });
    };
    host.put("to/a.txt", "taken");
    paste();
    olo_kit::lint::until_drawn(&window, "the paste to ask", |app, _| app.home_ops.iter().any(|op| matches!(op.phase, Phase::Conflict)));
    paste();
    assert_eq!(ask(&window, |app, _| app.home_ops.len()), 1, "one Cut pasted twice at once");
    settle(&window, Choice::Stop);
    assert_eq!((host.read("a.txt").as_deref(), host.read("to/a.txt").as_deref()), (Some("a"), Some("taken")));
    paste();
    settle(&window, Choice::Replace);
    assert_eq!((host.read("a.txt"), host.read("to/a.txt").as_deref()), (None, Some("a")), "pasted again");
    host.put("a.txt", "another");
    assert!(promise::claim(&offer, &dir).is_err(), "a Cut was pasted twice");
    paste();
    settle(&window, Choice::Replace);
    window.close();
    assert_eq!((host.read("a.txt").as_deref(), host.read("to/a.txt").as_deref(), dir.join("a.txt").exists()), (Some("another"), Some("a"), false));
}

/// A file cut on a host and pasted here once another has its name there: neither that one
/// nor the one cut is taken. (Fault: the host was asked by the path alone, so the other one
/// was downloaded and put in the Trash.)
#[test]
fn a_cut_pasted_here_takes_only_the_file_that_was_cut() {
    if !alone("a_cut_pasted_here_takes_only_the_file_that_was_cut") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("a.txt", "cut");
    let id = "ops-cut-swapped";
    let (window, _) = file_manager(id, &host, "a.txt");
    let offer = offered(id, &host, &["a.txt"], true);
    std::fs::rename(host.home.join("a.txt"), host.home.join("b.txt")).unwrap();
    host.put("a.txt", "another");
    let here = dir.join("here");
    std::fs::create_dir(&here).unwrap();
    let _ = promise::claim(&offer, &here);
    olo_kit::lint::until_drawn(&window, "why it didn’t come", |app, _| app.home_ops.is_empty() && app.toast.is_some());
    window.close();
    assert_eq!((names(&here), host.items(), host.trashed()), (vec![], vec!["a.txt".to_owned(), "b.txt".into()], vec![]));
}

/// Empty Trash asked and confirmed while a Cut pasted here is still coming: what was in the
/// Trash as it was asked goes, with what was on its way there; and the originals that come to
/// it after stay, for Undo to take back, as does an item put back and trashed again while the
/// question was up; and what is gone for good is no step of Undo's. (Faults: the question gave
/// the number there then, and the originals were deleted with the rest; that item went by which
/// one it is, though its owner had it back; Undo failed at what was gone each time it was
/// asked, and never came to the steps before.)
#[test]
fn empty_trash_deletes_only_what_it_asked_about() {
    if !alone("empty_trash_deletes_only_what_it_asked_about") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (moving, begun) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (moving, wait) = (Mutex::new(moving), Mutex::new(wait));
    let host = Host::start(
        &dir,
        Arc::new(move |from_app, bytes| {
            if from_app && holds(bytes, "\"let_go\"") {
                moving.lock().unwrap().send(()).unwrap();
                wait.lock().unwrap().recv_timeout(HANG_GUARD).unwrap();
            }
            true
        }),
    );
    for file in ["old.txt", "again.txt", "coming.txt", "a.txt"] {
        host.put(file, file);
    }
    let id = "ops-empty";
    let (window, win) = file_manager(id, &host, "old.txt");
    job(&window, win, JobKind::Trash, &["old.txt", "again.txt"].map(|name| armada_path(id, &format!("~/{name}"))), None);
    settle(&window, Choice::Stop);
    let here = dir.join("here");
    std::fs::create_dir(&here).unwrap();
    assert_eq!(promise::claim(&offered(id, &host, &["a.txt"], true), &here), Ok(()));
    begun.recv_timeout(HANG_GUARD).expect("the original never moved");
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/coming.txt")], None);
    ask(&window, |app, cx| app.command("files:empty-trash", cx));
    let asked = question(&window, "Empty the Trash");
    job(&window, win, JobKind::Restore, &[armada_path(id, "~/.local/share/Trash/files/again.txt")], None);
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/again.txt")], None);
    press("Empty the Trash", &asked, "Empty Trash");
    olo_kit::lint::until_drawn(&window, "Empty Trash behind the paste", |app, _| app.home_ops.len() == 5);
    go.send(()).unwrap();
    settle(&window, Choice::Stop);
    assert_eq!((host.trashed(), names(&here)), (vec!["a.txt".to_owned(), "again.txt".into()], vec!["a.txt".to_owned()]));
    // (No number: what was still coming could have changed it.)
    assert!(asked.iter().any(|n| n.name.as_deref() == Some("The items in it are deleted for good.")), "it gave a number");
    let undone = || {
        undo(&window, false);
        (host.items(), host.trashed())
    };
    assert_eq!(undone(), (vec!["again.txt".to_owned()], vec!["a.txt".to_owned()]), "trashed again, undone");
    assert_eq!(undone(), (vec![], vec!["a.txt".to_owned(), "again.txt".into()]), "put back, undone");
    assert_eq!(undone(), (vec!["a.txt".to_owned()], vec!["again.txt".to_owned()]), "the paste undone");
    assert_eq!(next_undo(&window), None, "what is gone for good is there to undo");
    window.close();
}

/// Undo comes to every step before one whose items were deleted for good meanwhile: where
/// the app emptied the Trash of the file a copy had replaced, and where all it knows is that
/// an item it put there isn't there any more (an emptying stopped partway, another program's).
/// Each is said once, and the rest of its step can still be undone. (Fault: the same Undo
/// failed for ever, and none before it was ever reached.)
#[test]
fn undo_passes_over_what_is_gone_for_good() {
    if !alone("undo_passes_over_what_is_gone_for_good") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    for (file, text) in [("a.txt", "new"), ("first", "first"), ("last", "last"), ("to/a.txt", "old")] {
        host.put(file, text);
    }
    let id = "ops-undo-gone";
    let (window, win) = file_manager(id, &host, "last");
    ask(&window, move |app, cx| app.file_manager_rename(win, armada_path(id, "~/first"), "renamed".into(), cx));
    settle(&window, Choice::Stop);
    job(&window, win, JobKind::Copy, &[armada_path(id, "~/a.txt")], Some(armada_path(id, "~/to")));
    settle(&window, Choice::Replace);
    assert_eq!((host.read("to/a.txt").as_deref(), host.trashed()), (Some("new"), vec!["a.txt".to_owned()]));
    empty_trash(&window, &host);
    let trash = host.home.join(".local/share/Trash");
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/last")], None);
    settle(&window, Choice::Stop);
    std::fs::remove_file(trash.join("files/last")).unwrap();
    std::fs::remove_file(trash.join("info/last.trashinfo")).unwrap();

    let undone = || {
        undo(&window, false);
        (host.items(), host.read("to/a.txt"), next_undo(&window))
    };
    let items = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect::<Vec<_>>();
    let (copy, rename) = (Some("Copy".to_owned()), Some("Edit Name".to_owned()));
    assert_eq!(undone(), (items(&["a.txt", "renamed", "to"]), Some("new".to_owned()), copy.clone()), "what isn’t in the Trash any more");
    assert_eq!(undone(), (items(&["a.txt", "renamed", "to"]), Some("new".to_owned()), copy), "what the copy replaced can’t be back");
    assert_eq!(undone(), (items(&["a.txt", "renamed", "to"]), None, rename), "the copy itself");
    assert_eq!(undone(), (items(&["a.txt", "first", "to"]), None, None), "the step before");
    window.close();
}

/// The Trash of a host whose `.local/share` is a link inside its home is shown as the Trash, with
/// Restore for what is in it and nothing to be put there but by Move to Trash. (Fault: it was shown by
/// the folder the link leads to, as any folder is, with Edit Name and Move to Trash.)
#[test]
fn a_hosts_trash_reached_by_a_link_is_shown_as_its_trash() {
    if !alone("a_hosts_trash_reached_by_a_link_is_shown_as_its_trash") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("Data/share/keep", "");
    host.put("note", "note");
    host.put("shown", "");
    std::fs::create_dir_all(host.home.join(".local")).unwrap();
    std::os::unix::fs::symlink("../Data/share", host.home.join(".local/share")).unwrap();
    let id = "ops-trash-link";
    let (window, win) = file_manager(id, &host, "note");
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/note")], None);
    settle(&window, Choice::Stop);
    ask(&window, |app, cx| app.command("files:go-trash", cx));
    assert!(comes_listed(&window, "note"), "the Trash isn’t shown");
    let shown = ask(&window, |app, cx| {
        let view = app.shown_file_manager().unwrap().view.read(cx);
        (view.pane_trash() == Some(view.current_dir()), view.pane_takes_items())
    });
    assert_eq!(shown, (true, false));
    ask(&window, move |app, cx| app.shown_file_manager().unwrap().view.send(cx, FolderMsg::Select(vec![armada_path(id, "~/.local/share/Trash/files/note")])));
    olo_kit::lint::until_drawn(&window, "the note to be selected", |app, cx| !app.shown_file_manager().unwrap().view.read(cx).selected_paths().is_empty());
    ask(&window, |app, cx| app.command("files:restore", cx));
    settle(&window, Choice::Stop);
    window.close();
    assert_eq!((host.read("note").as_deref(), host.trashed()), (Some("note"), vec![]));
}

struct RestoreMode(std::fs::File, std::fs::Permissions);

impl RestoreMode {
    fn change(path: PathBuf, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = std::fs::File::open(path).unwrap();
        let original = folder.metadata().unwrap().permissions();
        folder.set_permissions(std::fs::Permissions::from_mode(mode)).unwrap();
        Self(folder, original)
    }
}

impl Drop for RestoreMode {
    fn drop(&mut self) {
        if let Err(error) = self.0.set_permissions(self.1.clone())
            && !std::thread::panicking()
        {
            panic!("could not restore the Trash folder permissions: {error}");
        }
    }
}

/// Empty Trash where the host can't look at the records of what is in it asks about that, and says why
/// it stays. (Fault: it said that the Trash was empty.)
#[test]
fn empty_trash_says_why_what_the_host_cannot_look_at_stays() {
    // SAFETY: no arguments, no failure.
    if !alone("empty_trash_says_why_what_the_host_cannot_look_at_stays") || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("shown", "");
    host.put(".local/share/Trash/files/note", "note");
    let info = host.home.join(".local/share/Trash/info");
    std::fs::create_dir(&info).unwrap();
    let restore = RestoreMode::change(info, 0);
    let (window, _) = file_manager("ops-empty-unread", &host, "shown");
    ask(&window, |app, cx| app.command("files:empty-trash", cx));
    let asked = question(&window, "Empty the Trash");
    press("Empty the Trash", &asked, "Empty Trash");
    olo_kit::lint::until_drawn(&window, "why the note stays", |app, _| app.toast.is_some());
    settle(&window, Choice::Stop);
    let said = ask(&window, |app, _| app.toast.clone().map(|(said, _)| said));
    window.close();
    drop(restore);
    assert!(asked.iter().any(|n| n.name.as_deref() == Some("The item in it is deleted for good.")), "{asked:?}");
    assert_eq!((said.as_deref(), host.trashed()), (Some("“note” couldn’t be removed: Permission denied (os error 13)."), vec!["note".to_owned()]));
}

#[test]
fn empty_trash_translates_the_reason_but_keeps_the_host_name_and_unknown_errors() {
    if !alone_in("de", "empty_trash_translates_the_reason_but_keeps_the_host_name_and_unknown_errors") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    assert_eq!(olo_kit::words::current().code, "de");
    let quoted = "Pat's ” couldn’t be removed: notes";
    let os = "Input/output error (os error 5)";
    let custom = "host's own message (os error 123456)";
    let mut mismatches = Vec::new();
    for (id, name, reason, errno, translated) in [
        ("ops-io", quoted, os, Some(5), Some("Ein-/Ausgabefehler (5)")),
        ("ops-old", "old.txt", os, None, Some(os)),
        ("ops-other", "new.txt", custom, Some(123456), Some(custom)),
        ("ops-unknown-quoted", quoted, custom, Some(123456), Some(custom)),
        ("ops-old-quoted", quoted, os, None, None),
    ] {
        let dir = TestDir::new("ops");
        let host = Host::start(
            &dir,
            Arc::new(move |from_app, bytes| {
                if !from_app
                    && let Ok(mut msg) = serde_json::from_slice::<serde_json::Value>(bytes)
                    && msg["said"] == "done"
                    && msg["removed"] == 1
                {
                    msg["stopped"] = serde_json::json!({"code": "failed", "words": format!("“{name}” couldn’t be removed: {reason}.")});
                    if let Some(errno) = errno {
                        msg["stopped"]["removal"] = serde_json::json!({"name": name, "errno": errno});
                    }
                    *bytes = serde_json::to_vec(&msg).unwrap();
                    bytes.push(b'\n');
                }
                true
            }),
        );
        host.put("shown", "");
        host.put(".local/share/Trash/files/removed", "one disposable file");
        std::fs::create_dir(host.home.join(".local/share/Trash/info")).unwrap();
        let (window, _) = file_manager(id, &host, "shown");
        let before = olo_kit::window_count();
        ask(&window, |app, cx| app.command("files:empty-trash", cx));
        olo_kit::lint::until_drawn(&window, "the Empty Trash alert", move |app, _| olo_kit::window_count() > before || app.toast.is_some());
        let titles = olo_kit::ask_windows(HANG_GUARD, |cx| Some(cx.window_title().to_string()));
        let title = "Papierkorb auf";
        assert!(titles.iter().any(|s| s.starts_with(title)), "{id} had {titles:?}, {:?}", ask(&window, |app, _| app.toast.clone().map(|(t, _)| t)));
        let asked = question(&window, title);
        press(title, &asked, "Papierkorb leeren");
        olo_kit::lint::until_drawn(&window, "the host’s removal error", |app, _| app.toast.is_some());
        settle(&window, Choice::Stop);
        let text = ask(&window, |app, _| app.toast.clone().unwrap().0);
        window.close();
        let expected = match translated {
            Some(detail) => format!("„{name}“ konnte nicht entfernt werden: {detail}."),
            None => format!("“{name}” couldn’t be removed: {reason}."),
        };
        if text != expected {
            mismatches.push((id, text, expected));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

const TRASH_COUNT: usize = 18;

/// Make the listing large enough for two real Empty Trash requests. The extra
/// names stand for files already gone by the time the person answers. The host
/// checks what is still there against the identities in each request.
fn full_trash(dir: &Path) -> (Host, mpsc::Receiver<Vec<Trashed>>) {
    use fo::FolderSaid::{Items, Listed};

    SMALL_BATCHES.store(true, Ordering::Relaxed);
    let (sent, asks) = mpsc::channel();
    let host = Host::start(
        dir,
        Arc::new(move |from_app, bytes| {
            if from_app {
                if let Ok(Ask::EmptyTrash { only: Some(items), .. }) = serde_json::from_slice(bytes) {
                    sent.send(items).unwrap();
                }
                return true;
            }
            match serde_json::from_slice(bytes) {
                Ok(Items { id, items }) if items.iter().any(|item| item.name == "first" && item.visit.is_some()) => {
                    // The real items fit on a single page. Put the long names
                    // between them, regardless of directory order.
                    let (mut items, last): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| matches!(item.name.as_str(), "first" | "a.txt" | "locked"));
                    let gone = TRASH_COUNT - items.len() - last.len();
                    let suffix = "\u{1}".repeat(250);
                    items.extend((0..gone).map(|n| fo::FolderItem {
                        name: format!("{n:05}{suffix}"),
                        ident: Some(fo::Ident { dev: 0, ino: n as u64 }),
                        visit: Some(fo::Visit::default()),
                        ..Default::default()
                    }));
                    items.extend(last);
                    bytes.clear();
                    serde_json::to_writer(&mut *bytes, &Items { id, items }).unwrap();
                    bytes.push(b'\n');
                }
                Ok(Listed { id, dir, free_bytes, .. }) if dir == fo::TRASH_FILES => {
                    *bytes = serde_json::to_vec(&Listed { id, dir, free_bytes, count: TRASH_COUNT as u64 }).unwrap();
                    bytes.push(b'\n');
                }
                _ => {}
            }
            true
        }),
    );
    (host, asks)
}

/// Check the requests the app actually sent, including which real files
/// were in each one.
fn check_empty_asks(asks: mpsc::Receiver<Vec<Trashed>>, beside_first: &str) {
    let batches: Vec<_> = asks.try_iter().collect();
    assert_eq!(batches.len(), 2, "Empty Trash requests");
    assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), TRASH_COUNT);
    let real = |batch: usize| batches[batch].iter().map(|item| item.name.as_str()).filter(|name| !name.ends_with('\u{1}')).collect::<HashSet<_>>();
    assert_eq!(real(0), HashSet::from(["first", beside_first]));
    assert_eq!(real(1), HashSet::from(["last", "tail"]));
    let suffix = "\u{1}".repeat(250);
    let mut padding: Vec<_> = batches.iter().flatten().filter_map(|item| item.name.strip_suffix(&suffix)).collect();
    assert_eq!(padding.len(), TRASH_COUNT - 4);
    padding.sort_unstable();
    for (index, name) in padding.into_iter().enumerate() {
        assert_eq!(name, format!("{index:05}"));
    }
    // The long names alone exceeded the host's full limit in the original fixture.
    assert_eq!(MAX_ASK, 16 * 1024 * 1024);
    let sample = batches.iter().flatten().find(|item| item.name.ends_with(&suffix)).unwrap();
    let entry = serde_json::to_vec(sample).unwrap().len() + 1;
    assert!((11_500 - 4) * entry > MAX_ASK);
    let size = |items| serde_json::to_vec(&Ask::EmptyTrash { id: u64::MAX, only: Some(items) }).unwrap().len() + 1;
    assert!(batches.iter().all(|items| size(items.clone()) <= TRASH_BYTES));
    assert!(size(batches.into_iter().flatten().collect()) > TRASH_BYTES, "one ask has room for them");
}

/// Empty Trash of more than one ask has room to name removes all that the question said it
/// would, also a file with no record whose other name went with the ask before. (Faults: it
/// named as many as it had room for, and ended as if that were all; and that other name was
/// taken for a file edited since the question.)
#[test]
fn empty_trash_removes_more_than_one_ask_has_room_for() {
    if !alone("empty_trash_removes_more_than_one_ask_has_room_for") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (host, asks) = full_trash(&dir);
    host.put("a.txt", "a");
    let id = "ops-empty-many";
    let (window, win) = file_manager(id, &host, "a.txt");
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/a.txt")], None);
    settle(&window, Choice::Stop);
    let files = host.home.join(fo::TRASH_FILES);
    std::fs::write(files.join("first"), "linked").unwrap();
    std::fs::hard_link(files.join("first"), files.join("last")).unwrap();
    std::fs::write(files.join("tail"), "tail").unwrap();
    let asked = empty_trash(&window, &host);
    assert!(asked.iter().any(|n| n.name.as_deref() == Some("The 18 items in it are deleted for good.")), "{asked:?}");
    let said = ask(&window, |app, _| app.toast.clone());
    window.close();
    check_empty_asks(asks, "a.txt");
    assert_eq!(said, None);
}

/// Empty Trash of more than one ask has room to name goes on after the ask with an item that
/// can't be removed: that alone stays, and is named. Undo passes over what the later ask removed,
/// and still tries what may be there of the first. (Fault: it ended with the first ask, and
/// thousands of items stayed.)
#[test]
fn empty_trash_goes_on_after_an_ask_with_an_item_that_stays() {
    // SAFETY: no arguments, no failure.
    if !alone("empty_trash_goes_on_after_an_ask_with_an_item_that_stays") || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (host, asks) = full_trash(&dir);
    host.put("first", "first");
    host.put("last", "last");
    let id = "ops-empty-on";
    let (window, win) = file_manager(id, &host, "last");
    for name in ["first", "last"] {
        job(&window, win, JobKind::Trash, &[armada_path(id, &format!("~/{name}"))], None);
        settle(&window, Choice::Stop);
    }
    // (A folder nobody may look into, with something in it.)
    let files = host.home.join(olo_armada_proto::folders::TRASH_FILES);
    let shut = files.join("locked/shut");
    std::fs::create_dir_all(shut.join("in")).unwrap();
    let restore = RestoreMode::change(shut, 0o300);
    std::fs::write(files.join("tail"), "tail").unwrap();
    let scope = ask(&window, move |app, _| app.changing_in(win)).expect("its host");
    let items = calls::in_trash(&scope).unwrap();
    assert!(emptied_at_once(&items) < items.len(), "one ask has room for them");
    ask(&window, move |app, cx| app.empty_host_trash(win, scope, InTrash { items, coming: Vec::new(), counted: true }, cx));
    settle(&window, Choice::Stop);
    drop(restore);
    let said = ask(&window, |app, _| app.toast.clone().map(|(said, _)| said));
    let slots = ask(&window, move |app, _| app.host_undo[id].next_undo().unwrap().change.trashed.iter().map(|r| r.slot.clone()).collect::<Vec<_>>());
    assert_eq!(slots, ["first"]);
    let undone = next_undo(&window).is_some();
    undo(&window, false);
    let then = next_undo(&window);
    window.close();
    check_empty_asks(asks, "locked");
    assert_eq!((host.trashed(), said), (vec!["locked".to_owned()], Some("“locked” couldn’t be removed: Permission denied (os error 13).".to_owned())));
    assert_eq!((undone, then), (true, None), "the step of what went with the first ask, and none for the rest");
}

/// A name given while the host is long in answering at all, and stopped: the item keeps the
/// one it has, and the host is never asked. (Fault: "Stopped." was said, and the host was asked
/// for the name once it answered; its own look at a Stop came too late now and then.)
#[test]
fn a_change_stopped_before_the_host_answers_is_never_made() {
    if !alone("a_change_stopped_before_the_host_answers_is_never_made") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let asked = Arc::new(AtomicBool::new(false));
    let asking = asked.clone();
    let (quiet, slow) = (
        Host::quiet(&dir.join("a")),
        Host::start(
            &dir.join("b"),
            Arc::new(move |from_app, bytes| {
                if !from_app && holds(bytes, "\"hello\"") {
                    let _ = wait.lock().unwrap().recv_timeout(HANG_GUARD);
                }
                if from_app && holds(bytes, "\"ask\":\"rename\"") {
                    asking.store(true, Ordering::Release);
                }
                true
            }),
        ),
    );
    for host in [&quiet, &slow] {
        host.put("a.txt", "a");
    }
    let id = "ops-slow-open";
    let (window, win) = file_manager(id, &quiet, "a.txt");
    ask(&window, move |app, cx| app.disconnect_host(id, cx));
    connect(&window, id, &slow);
    ask(&window, move |app, cx| {
        app.file_manager_asked(Some(win), FolderAsk::Rename { win: Some(win), path: armada_path(id, "~/a.txt"), name: "b.txt".into() }, cx);
    });
    // (Its row comes only once the host's worker has begun it: what it waits for by then is
    // the stream.)
    olo_kit::lint::until_drawn(&window, "the change under way", |app, _| app.home_ops.iter().any(|op| op.shown));
    ask(&window, |app, cx| {
        let op = app.home_ops.last().expect("no change under way").id;
        app.message(Msg::HomeOp(Told::Stop(op)), cx);
    });
    drop(go);
    settle(&window, Choice::Stop);
    window.close();
    assert_eq!((slow.items(), asked.load(Ordering::Acquire)), (vec!["a.txt".to_owned()], false));
}

/// Undo of New Folder, where another folder has had its name since: that one is the
/// person's and stays. (Fault: Undo went by the path, and put it in the Trash.)
#[test]
fn undo_of_a_new_folder_leaves_another_of_its_name() {
    if !alone("undo_of_a_new_folder_leaves_another_of_its_name") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("a.txt", "a");
    let (window, _) = file_manager("ops-new-folder", &host, "a.txt");
    ask(&window, |app, cx| app.command("files:new-folder", cx));
    olo_kit::lint::until_drawn(&window, "the new folder", |app, cx| {
        cx.invalidate();
        app.host_undo_names().0.is_some()
    });
    std::fs::rename(host.home.join("New Folder"), host.home.join("Mine")).unwrap();
    host.put("New Folder/note", "not to lose");
    undo(&window, false);
    window.close();
    assert_eq!((host.read("New Folder/note").as_deref(), host.trashed()), (Some("not to lose"), vec![]));
}

/// A name that isn't UTF-8 is told from the one it is shown as: moving it to the Trash is
/// refused in words that name it, and the other stays. (Fault: the host was asked for the
/// name as shown, which was the other's.)
#[test]
fn a_name_that_is_not_text_is_never_taken_for_the_one_it_is_shown_as() {
    if !alone("a_name_that_is_not_text_is_never_taken_for_the_one_it_is_shown_as") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    std::fs::write(host.home.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")), "its own").unwrap();
    host.put("caf\u{fffd}.txt", "another");
    let id = "ops-bytes";
    let (window, win) = file_manager(id, &host, "caf\u{fffd}.txt");
    job(&window, win, JobKind::Trash, &[armada_path(id, "~/caf\u{fffd}.txt")], None);
    settle(&window, Choice::Stop);
    let trashed = host.trashed();
    assert!(comes_named(&window, "“caf\u{fffd}.txt” has a name that can’t be sent to the host."), "why wasn’t said; the Trash has {trashed:?}");
    window.close();
    assert_eq!((trashed, host.items().len()), (vec![], 2));
}

/// An Undo or a Redo that can't all be done: what did go back has what it had replaced in its
/// place again, whatever became of the others; and a copy that has gone from the Trash since
/// leaves the file it would replace where it is. (Faults: an item that couldn't go back kept
/// in the Trash what the others had replaced; the file made way for a copy that never came.)
#[test]
fn an_undo_that_cannot_all_be_done_loses_nothing() {
    if !alone("an_undo_that_cannot_all_be_done_loses_nothing") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    let all = ["from/a.txt", "from/b.txt", "to/a.txt", "to/b.txt"];
    for path in all {
        host.put(path, path);
    }
    let there = || all.map(|path| host.read(path));
    let as_it_was = there();
    let id = "ops-undo-partly";
    let (window, win) = file_manager(id, &host, "from");
    let to = |kind, names: &[&str]| {
        let items: Vec<_> = names.iter().map(|name| armada_path(id, &format!("~/from/{name}"))).collect();
        job(&window, win, kind, &items, Some(armada_path(id, "~/to")));
        settle(&window, Choice::Replace);
    };
    to(JobKind::Move, &["a.txt", "b.txt"]);
    host.put("from/b.txt", "in its way");
    undo(&window, false);
    let [a, _, old_a, _] = as_it_was.clone();
    assert_eq!(there(), [a.clone(), Some("in its way".into()), old_a.clone(), Some("from/b.txt".into())], "one of two undone");
    std::fs::remove_file(host.home.join("from/b.txt")).unwrap();
    undo(&window, false);
    assert_eq!((there(), host.trashed()), (as_it_was.clone(), vec![]), "and the other");

    to(JobKind::Copy, &["a.txt"]);
    assert_eq!(there()[2], a, "the copy");
    undo(&window, false);
    assert_eq!((there(), host.trashed()), (as_it_was.clone(), vec!["a 2.txt".to_owned()]), "the copy undone");
    std::fs::remove_file(host.home.join(olo_armada_proto::folders::TRASH_FILES).join("a 2.txt")).unwrap();
    undo(&window, true);
    window.close();
    assert_eq!((there(), host.trashed()), (as_it_was, vec![]), "a copy that has gone, done again");
}

/// Undo stopped once an item couldn't go back says why that one couldn't, and has it there to
/// undo again. (Fault: it said "Stopped." and no more, as if the rest were all there was to
/// ask for.)
#[test]
fn an_undo_stopped_after_a_refusal_says_what_was_refused() {
    if !alone("an_undo_stopped_after_a_refusal_says_what_was_refused") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (answering, answered) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (answering, wait) = (Mutex::new(answering), Mutex::new(wait));
    let host = Host::start(
        &dir,
        Arc::new(move |from_app, bytes| {
            if !from_app && holds(bytes, "\"said\":\"done\"") {
                answering.lock().unwrap().send(()).unwrap();
                let _ = wait.lock().unwrap().recv_timeout(HANG_GUARD);
            }
            true
        }),
    );
    for name in ["one", "two"] {
        host.put(name, name);
    }
    let id = "ops-undo-refused";
    let (window, win) = file_manager(id, &host, "one");
    job(&window, win, JobKind::Trash, &["one", "two"].map(|name| armada_path(id, &format!("~/{name}"))), None);
    settle(&window, Choice::Stop);
    let undoes = next_undo(&window);
    host.put("one", "another");
    ask(&window, |app, cx| app.host_undo_redo(false, cx));
    answered.recv_timeout(HANG_GUARD).expect("the host never answered");
    ask(&window, |app, cx| {
        let op = app.home_ops[0].id;
        app.message(Msg::HomeOp(Told::Stop(op)), cx);
    });
    drop(go);
    settle(&window, Choice::Stop);
    let said = ask(&window, |app, _| app.toast.clone());
    assert_eq!(said, Some(("There’s already an item named “one” where it came from, so it was left in the Trash.".to_owned(), true)));
    assert_eq!((host.read("one").as_deref(), host.trashed(), next_undo(&window)), (Some("another"), vec!["one".to_owned()], undoes));
    window.close();
}

/// A Cut is of the item its row showed as the person pressed, though another has its name by
/// then and the window hasn't heard: pasted here, that other one is neither taken nor moved.
/// (Fault: the Cut asked what the host had said last, which was of the other.)
#[test]
fn a_cut_is_of_the_item_its_row_showed() {
    if !alone("a_cut_is_of_the_item_its_row_showed") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    host.put("a.txt", "the one shown");
    let id = "ops-cut-row";
    let (window, _) = file_manager(id, &host, "a.txt");
    let (path, home) = (armada_path(id, "~/a.txt"), host.home.clone());
    ask(&window, move |app, cx| {
        put(&home.join("another"), "another");
        std::fs::rename(home.join("another"), home.join("a.txt")).unwrap();
        // (The host's word of it, which this window hears once this is done.)
        let now = std::fs::symlink_metadata(home.join("a.txt")).unwrap();
        let another = fo::FolderItem {
            name: "a.txt".into(),
            kind: fo::ItemKind::File,
            mode: now.mode(),
            size: now.len(),
            ident: Some(fo::Ident { dev: now.dev(), ino: now.ino() }),
            ..fo::FolderItem::default()
        };
        crate::file_manager::host_says(id, fo::FolderSaid::Changed { dir: String::new(), items: vec![another], gone: vec![], relist: false });
        app.shown_file_manager().unwrap().view.update(cx, |view, cx| {
            view.select_paths(std::slice::from_ref(&path));
            view.run("cut", cx);
        });
    });
    let here = dir.join("here");
    std::fs::create_dir(&here).unwrap();
    let _ = promise::claim(&promise_in(&forms(&on_clipboard())), &here);
    olo_kit::lint::until_drawn(&window, "why it didn’t come", |app, _| app.home_ops.is_empty() && app.toast.is_some());
    window.close();
    assert_eq!((names(&here), host.read("a.txt").as_deref(), host.trashed()), (vec![], Some("another"), vec![]));
}

/// Items cut and pasted on their own host are on the clipboard as copied, from where they are
/// now; but not in the place of what was copied since. (Faults: a copy made in another program
/// as the paste ended was lost; and one made in another File Manager then was there, and
/// nothing came of pasting it.)
#[test]
fn what_was_cut_and_moved_never_takes_the_place_of_a_newer_copy() {
    if !alone("what_was_cut_and_moved_never_takes_the_place_of_a_newer_copy") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let host = Host::quiet(&dir);
    for path in ["a.txt", "b.txt", "c.txt", "to/b.txt"] {
        host.put(path, path);
    }
    let id = "ops-clipboard";
    let (window, win) = file_manager(id, &host, "b.txt");
    let cut = |name: &str| {
        olo_folder_view::copy_clip(cut_clip(id, &host, &[name]));
        armada_path(id, &format!("~/{name}"))
    };
    let paste = |cut| {
        let to = armada_path(id, "~/to");
        ask(&window, move |app, cx| {
            let files = IncomingFiles::Cut(vec![cut]);
            app.file_manager_asked(Some(win), FolderAsk::Incoming { win, from: to.clone(), connection: crate::file_manager::connection_of(&to), dest: to, files }, cx);
        });
    };
    paste(cut("a.txt"));
    settle(&window, Choice::Stop);
    let moved = forms(&on_clipboard());
    let copied = olo_kit_base::clipboard::FILES.iter().find_map(|mime| moved.iter().find(|(m, _)| m == mime).and_then(|(m, data)| olo_kit_base::clipboard::copied_files(m, data)));
    assert_eq!(copied, Some((vec![armada_path(id, "~/to/a.txt")], false)), "what moved isn’t there to paste again");
    promise_in(&moved);

    paste(cut("b.txt"));
    olo_kit::lint::until_drawn(&window, "the paste to ask", |app, _| app.home_ops.iter().any(|op| matches!(op.phase, Phase::Conflict)));
    let newer = olo_kit::ClipboardItem::new_string("copied since".into());
    olo_kit::clipboard::write(newer.clone());
    settle(&window, Choice::Replace);
    assert_eq!((host.read("b.txt"), host.read("to/b.txt").as_deref()), (None, Some("b.txt")));
    assert_eq!(on_clipboard(), newer, "a newer copy was lost");

    // (One copied in another File Manager right as what moved is about to be there instead:
    // its own promise is what other apps paste it by.)
    let (tell, copied) = mpsc::channel();
    let newer = armada_path(id, "~/to/a.txt");
    // Cut makes a promise too. Install the hook after Cut, before
    // Paste can start the move that replaces the promise.
    let item = cut("c.txt");
    *crate::file_manager::PROMISING.lock().unwrap() = Some(Box::new(move || {
        let clip = olo_folder_view::holder().clip_of(&[newer], None).expect("a clip of it");
        let offer = promise_in(&clip);
        olo_folder_view::copy_clip(clip);
        tell.send(offer).unwrap();
    }));
    paste(item);
    settle(&window, Choice::Stop);
    // This read follows the display's attempt to replace the Cut.
    // The other File Manager's write may still be queued behind it.
    drop(on_clipboard());
    let copied = copied.try_recv().expect("the other File Manager never got to copy");
    window.close();
    assert_eq!(promise_in(&forms(&on_clipboard())), copied);
    assert!(promise::hold(&copied.token).is_some(), "the newer copy can’t be pasted in another app");
}

/// A host's address edited while what was asked of the old one is still on its way: files
/// pasted there but read off the clipboard only now stay here, and an upload that ends now
/// moves the new one's File Manager nowhere. (Faults: the files went to the new one and their
/// originals to the Trash here; its window went to the folder, and chose items, that the
/// upload had gone to on the old.)
#[test]
fn what_ends_after_an_address_is_edited_leaves_the_new_host_alone() {
    if !alone("what_ends_after_an_address_is_edited_leaves_the_new_host_alone") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = TestDir::new("ops");
    let (ending, ended) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (ending, wait) = (Mutex::new(ending), Mutex::new(wait));
    let (old, new) = (
        Host::start(
            &dir.join("a"),
            Arc::new(move |from_app, bytes| {
                if !from_app && holds(bytes, "\"committed\"") {
                    ending.lock().unwrap().send(()).unwrap();
                    wait.lock().unwrap().recv_timeout(HANG_GUARD).unwrap();
                }
                true
            }),
        ),
        Host::quiet(&dir.join("b")),
    );
    for host in [&old, &new] {
        host.put("inbox/keep", "");
    }
    let mine = ["first", "late", "last"].map(|name| dir.join("mine").join(name));
    for file in &mine {
        put(file, "mine");
    }
    let [first, late, last] = mine.clone();
    let id = "ops-late";
    let (window, win) = file_manager(id, &old, "inbox");
    let (home, inbox) = (armada_path(id, "~"), armada_path(id, "~/inbox"));
    let (from, dest) = (home.clone(), inbox.clone());
    ask(&window, move |app, cx| app.upload_incoming(win, from, dest, IncomingFiles::Paths(vec![first]), cx));
    ended.recv_timeout(HANG_GUARD).expect("the upload never ended");
    let asked_of = crate::file_manager::connection_of(&home);
    ask(&window, move |app, cx| app.disconnect_host(id, cx));
    connect(&window, id, &new);
    ask(&window, move |app, cx| {
        (app.active_tree, app.selected_files) = (Some("t".into()), Some(win));
        cx.invalidate();
    });
    go.send(()).unwrap();
    settle(&window, Choice::Stop);
    let shows = |window: &WindowHandle<ArmadaApp>| ask(window, |app, cx| app.shown_file_manager().unwrap().view.read(cx).current_dir());
    assert_eq!(shows(&window), home, "the new host’s files went where the old one’s upload did");

    // (The clipboard's answer to a paste in the old one, then to one in the new.)
    let connections = [asked_of, crate::file_manager::connection_of(&home)];
    ask(&window, move |app, cx| {
        let view = &app.shown_file_manager().unwrap().view;
        for (connection, file) in connections.into_iter().zip([late, last]) {
            view.send(cx, FolderMsg::FilesPasted { win, from: home.clone(), dest: inbox.clone(), connection, paths: vec![file], cut: true });
        }
    });
    let pasted = mine[2].clone();
    olo_kit::lint::until_drawn(&window, "the paste in the new one to end", move |app, cx| {
        cx.invalidate();
        app.home_uploads.is_empty() && !pasted.exists()
    });
    window.close();
    assert_eq!((names(&new.home.join("inbox")), mine.map(|file| file.exists())), (vec!["keep".to_owned(), "last".into()], [true, true, false]));
}
