//! An Antigravity agent's rules folder is its workspace too: what it or a
//! person puts there is still there after the next start. Armada's skills
//! are copies in the folder of the agent's run, and go with it.
use super::*;
use olo_armada_proto::integrations::{Scope, Skill};
use std::{
    cell::Cell,
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    io::Write as _,
    os::{
        fd::IntoRawFd as _,
        unix::{
            ffi::OsStrExt as _,
            fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _, symlink},
            net::UnixListener,
        },
    },
    path::Path,
    rc::Rc,
    sync::mpsc,
};

const HANG_GUARD: Duration = Duration::from_secs(75);
const RULES: &str = "the rules of now";
/// The agent's program: a stand-in that writes down how it was started,
/// with a NUL after each argument, and ends as soon as it is told to.
const PROGRAM: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\0' "$a"; done > "$OLO_ARMADA_AGENT.argv.part"
mv "$OLO_ARMADA_AGENT.argv.part" "$OLO_ARMADA_AGENT.argv"
exec cat
"#;

struct Host {
    eng: Arc<ArmadaEngine>,
    dir: PathBuf,
    _kept: Option<TestDir>,
}

impl Host {
    fn new() -> Self {
        let (eng, dir) = test_engine();
        Self::of(eng, dir.to_path_buf(), Some(dir))
    }

    /// Agent `site/qa` with the skill `notes`: SKILL.md, a script that can be run and a file.
    fn of(eng: Arc<ArmadaEngine>, dir: PathBuf, kept: Option<TestDir>) -> Self {
        let (work, program) = (dir.join("work"), dir.join("program"));
        fs::create_dir_all(&work).unwrap();
        write(&program, PROGRAM);
        set_mode(&program, 0o755);
        eng.agy_auth.override_cli(CliKind::Antigravity, program);
        project(&eng, "site");
        eng.db.update_tree("site", |t| t.root_cwd = work.display().to_string()).unwrap();
        let mut manifest = AgentManifest::minimal("site", "qa", CliKind::Antigravity, work.to_string_lossy());
        manifest.policy.allow_token_pool = false;
        let host = Self { eng, dir, _kept: kept };
        host.ask(Request::AgentUpsert { manifest, start_now: false }).unwrap();
        host.source("one");
        host.import("notes");
        host
    }

    fn ask(&self, request: Request) -> Result<(), String> {
        let eng = self.eng.clone();
        let reply = guarded(move || ask(&eng, &CallerContext::operator(), request));
        if reply.ok { Ok(()) } else { Err(reply.error.unwrap_or_default()) }
    }

    fn source(&self, text: &str) {
        skill(&self.dir.join("work/source"), text);
    }

    fn skill(&self, change: Skill) {
        self.ask(Request::Skill { tree_id: "site".into(), scope: Scope::Project, change }).unwrap();
    }

    fn import(&self, name: &str) {
        self.skill(Skill::Import { name: name.into(), source: "source".into(), harnesses: vec![CliKind::Antigravity], preview: false });
    }

    fn update(&self, name: &str) {
        self.skill(Skill::Update { name: name.into(), preview: false });
    }

    fn remove(&self, name: &str) {
        self.skill(Skill::Remove { name: name.into() });
    }

    /// The agent's rules folder, as its start writes it.
    fn rules(&self) -> Result<PathBuf, String> {
        let id = self.eng.db.get_agent("site", "qa").unwrap().agent_id;
        let eng = self.eng.clone();
        guarded(move || eng.rules_folder(&id, RULES))
    }

    /// Starts the agent: the folders its program is given besides its own.
    fn begin(&self) -> Result<Vec<PathBuf>, String> {
        self.begin_by(|start| self.ask(start))
    }

    fn begin_by(&self, ask: impl FnOnce(Request) -> Result<(), String>) -> Result<Vec<PathBuf>, String> {
        let said = self.dir.join("work/qa.argv");
        let _ = fs::remove_file(&said);
        ask(Request::AgentStart { tree_id: "site".into(), handle: "qa".into() })?;
        wait("the program to start", || said.exists());
        let argv: Vec<_> = fs::read(&said).unwrap().split(|b| *b == 0).map(|a| PathBuf::from(OsStr::from_bytes(a))).collect();
        Ok(argv.windows(2).filter(|w| w[0] == Path::new("--add-dir")).map(|w| w[1].clone()).collect())
    }

    fn stop(&self) {
        self.ask(Request::AgentStop { tree_id: "site".into(), handle: "qa".into(), tree_subtree: false }).unwrap();
        wait("the run to end", || self.eng.endpoints.get("site", "qa").is_none());
    }

    /// Starts the agent and ends it: each skill its program found, by name, with its text.
    fn start(&self) -> Result<Vec<(String, String)>, String> {
        self.start_by(|start| self.ask(start))
    }

    /// [`Self::start`], with `change` made while the start takes an older release's folder
    /// over: right `when` it renames a file, "before old/SKILL.md" or "after" it.
    fn start_while(&self, when: &str, change: impl FnOnce() + 'static) -> Result<Vec<(String, String)>, String> {
        let made = Rc::new(Cell::new(false));
        let then = made.clone();
        // (On this thread, whose start it is.)
        ArmadaEngine::at_a_skills_rename(when, move || {
            change();
            then.set(true);
        });
        let found = self.start_by(|start| {
            let reply = ask(&self.eng, &CallerContext::operator(), start);
            if reply.ok { Ok(()) } else { Err(reply.error.unwrap_or_default()) }
        });
        assert!(made.get(), "the start was never {when}");
        found
    }

    fn start_by(&self, ask: impl FnOnce(Request) -> Result<(), String>) -> Result<Vec<(String, String)>, String> {
        let found = self.begin_by(ask)?.iter().flat_map(|folder| skills_in(&folder.join(".agents/skills"))).collect();
        self.stop();
        Ok(found)
    }

    /// The folder of skill `name` in the store, as it was saved with `text`.
    fn saved(&self, name: &str, text: &str) -> PathBuf {
        let mut revisions = fs::read_dir(self.dir.join("state/skills/objects")).unwrap().map(|e| e.unwrap().path().join(name));
        revisions.find(|saved| read(saved.join("SKILL.md")) == text).unwrap()
    }
}

/// A skill's files: SKILL.md with `text`, a file, and a script that can be run.
fn skill(at: &Path, text: &str) {
    write(&at.join("SKILL.md"), text);
    write(&at.join("extra.txt"), "extra");
    write(&at.join("scripts/run.sh"), "run");
    set_mode(&at.join("scripts/run.sh"), 0o755);
}

/// The skills Antigravity reads in `folder`, which passes over a link.
fn skills_in(folder: &Path) -> Vec<(String, String)> {
    let mut found = vec![];
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let at = entry.path().join("SKILL.md");
        if entry.file_type().unwrap().is_dir() && fs::symlink_metadata(&at).is_ok_and(|m| m.is_file()) {
            found.push((entry.file_name().into_string().unwrap(), read(at)));
        }
    }
    found.sort();
    found
}

fn found(skills: &[(&str, &str)]) -> Vec<(String, String)> {
    skills.iter().map(|(name, text)| (name.to_string(), text.to_string())).collect()
}

/// `work` on a thread of its own: a pipe opened there as a file would wait for ever.
fn guarded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(work()));
    rx.recv_timeout(HANG_GUARD).expect("it hung, or ended in a panic")
}

fn wait(what: &str, done: impl Fn() -> bool) {
    until(what, HANG_GUARD.as_secs(), &done);
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(&path).unwrap_or_else(|e| format!("{}: {e}", path.as_ref().display()))
}

fn mode(path: impl AsRef<Path>) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn private(path: &Path) {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path).unwrap();
}

fn pipe(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a path of the test's own.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

/// What was moved aside of `name` in `folder`, the oldest first.
fn kept(folder: &Path, name: &str) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(&format!("{name}.kept-"))).collect();
    found.sort();
    found
}

/// Every name under `folder`, with the file it is and when it was last written.
fn all_in(folder: &Path) -> Vec<(PathBuf, u64, (i64, i64))> {
    let mut found = vec![];
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            found.extend(all_in(&path));
        }
        found.push((path, meta.ino(), (meta.mtime(), meta.mtime_nsec())));
    }
    found.sort();
    found
}

/// A start gives the skills and changes nothing in the agent's own folder
/// of them: not its skill of the same name, nor a file of it with the
/// bytes that Armada's has, once that skill is taken away as well. Before
/// v2026.12.21 each start deleted the whole folder.
#[test]
fn a_start_changes_nothing_in_the_agents_own_skills() {
    let host = Host::new();
    let skills = host.rules().unwrap().join(".agents/skills");
    let (notes, outside) = (skills.join("notes"), host.dir.join("outside.txt"));
    write(&outside, "a person's");
    write(&notes.join("extra.txt"), "extra");
    write(&notes.join("scripts/cache/run.bin"), "cache");
    write(&skills.join("own/SKILL.md"), "its own skill");
    symlink(&outside, skills.join("own/link")).unwrap();
    let mut wrong = vec![];

    // Its folder can't be written in while a start gives the skill.
    let was = all_in(&skills);
    set_mode(&notes, 0o500);
    let first = host.start();
    set_mode(&notes, 0o700);
    if first != Ok(found(&[("own", "its own skill"), ("notes", "one")])) {
        wrong.push(format!("a folder of its own that can't be written in: {first:?}"));
    }
    host.remove("notes");
    let gone = host.start();
    if (&gone, all_in(&skills)) != (&Ok(found(&[("own", "its own skill")])), was) {
        wrong.push(format!("the skill taken away: {gone:?}, its extra.txt is now {:?}", read(notes.join("extra.txt"))));
    }

    write(&notes.join("SKILL.md"), "its own notes");
    let was = all_in(&skills);
    host.import("notes");
    let both = host.start();
    host.source("two");
    host.update("notes");
    let updated = host.start();
    let given = |text| Ok(found(&[("notes", "its own notes"), ("own", "its own skill"), ("notes", text)]));
    if (&both, &updated, all_in(&skills)) != (&given("one"), &given("two"), was) {
        wrong.push(format!("a skill of its own with the same name: {both:?}, then {updated:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A link, a file or a pipe in the place of its folder of skills is left
/// as it is, with what a link names, and the skills are given all the same.
#[test]
fn what_is_where_an_agents_skills_go_stops_no_start() {
    let host = Host::new();
    host.source("two");
    host.update("notes");
    let (agents, elsewhere) = (host.rules().unwrap().join(".agents"), host.dir.join("elsewhere"));
    for folder in ["skills/notes", "notes"] {
        write(&elsewhere.join(folder).join("SKILL.md"), "one");
        write(&elsewhere.join(folder).with_file_name(".olo-armada"), "");
    }
    let mut wrong = vec![];
    for (inside, way) in [(false, "link"), (false, "file"), (true, "link"), (true, "file"), (true, "pipe")] {
        let at = if inside { agents.join("skills") } else { agents.clone() };
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        match way {
            "link" => symlink(&elsewhere, &at).unwrap(),
            "file" => write(&at, "a file"),
            _ => pipe(&at),
        }
        let state = || (fs::symlink_metadata(&at).unwrap().ino(), all_in(&elsewhere));
        let was = state();
        let given = host.start().map(|skills| skills.contains(&("notes".into(), "two".into())));
        if (&given, state()) != (&Ok(true), was) {
            wrong.push(format!("a {way}, in .agents: {inside}: {given:?}"));
        }
        fs::remove_file(&at).unwrap();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An older release's folder, told by its empty marker, is taken over
/// once. Its copies of the skill given now and of one taken away are out
/// of use, renamed: a program that has one open still writes to it. The
/// agent's own skills stay in use, one with a saved skill's name too.
#[test]
fn an_older_releases_folder_is_taken_over_once_and_nothing_is_lost() {
    let host = Host::new();
    host.import("draft");
    host.import("old");
    host.source("two");
    host.update("old");
    host.remove("old");
    host.remove("draft");
    let skills = host.rules().unwrap().join(".agents/skills");
    let marker = skills.join(".olo-armada");
    write(&marker, "");
    for (name, text) in [("notes", "an edit"), ("old", "one"), ("draft", "its own draft"), ("own", "one")] {
        write(&skills.join(name).join("SKILL.md"), text);
    }
    write(&skills.join("notes/extra.txt"), "extra");
    let open = [marker.clone(), skills.join("notes/SKILL.md"), skills.join("old/SKILL.md")].map(|path| fs::OpenOptions::new().append(true).open(path).unwrap());
    set_mode(&marker, 0o000);
    let files = || all_in(&skills).into_iter().map(|(_, file, _)| file).collect::<BTreeSet<_>>();
    let was = files();

    let mut wrong = vec![];
    let given = host.start();
    if given != Ok(found(&[("draft", "its own draft"), ("own", "one"), ("notes", "one")])) {
        wrong.push(format!("given: {given:?}"));
    }
    for mut file in open {
        file.write_all(b" and later").unwrap();
    }
    for path in kept(&skills, ".olo-armada") {
        set_mode(&path, 0o600);
    }
    for (folder, name, text) in [(&skills, ".olo-armada", " and later"), (&skills.join("notes"), "SKILL.md", "an edit and later"), (&skills.join("old"), "SKILL.md", "one and later")] {
        let there: Vec<_> = kept(folder, name).iter().map(read).collect();
        if there != [text] {
            wrong.push(format!("kept of {}: {there:?}", folder.join(name).display()));
        }
    }
    host.remove("notes");
    host.start().unwrap();
    if !files().is_superset(&was) {
        wrong.push("a file that was there is gone".into());
    }

    // The marker is gone, so a skill written there now is the agent's.
    write(&skills.join("old/SKILL.md"), "one");
    let was = all_in(&skills);
    host.start().unwrap();
    if marker.exists() || all_in(&skills) != was {
        wrong.push("it was taken over again".into());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where the store can't say what an older release put in the folder, the
/// start is refused and nothing there changes: a skill taken away would
/// stay in use. Every saved revision of a skill with a folder there counts,
/// also of one given now. Once the store is mended, the next start does it
/// all.
#[test]
fn a_damaged_store_refuses_the_start_and_changes_nothing() {
    let host = Host::new();
    host.import("draft");
    host.source("two");
    host.update("notes");
    host.update("draft");
    host.remove("draft");
    let (skills, aside) = (host.rules().unwrap().join(".agents/skills"), host.dir.join("aside"));
    let older = |names: &[&str]| {
        let _ = fs::remove_dir_all(&skills);
        write(&skills.join(".olo-armada"), "");
        for name in names {
            write(&skills.join(name).join("SKILL.md"), "one");
        }
    };
    let wrong = std::cell::RefCell::new(vec![]);
    // `at` of the store is as `damage` leaves it for a start, and then as it was.
    let refused = |what: &str, at: &Path, damage: &dyn Fn(&Path)| {
        older(&["notes", "draft"]);
        fs::rename(at, &aside).unwrap();
        damage(at);
        let was = all_in(&skills);
        let given = host.start();
        if given.is_ok() || all_in(&skills) != was {
            wrong.borrow_mut().push(format!("{what}: {given:?}, its marker is there: {}", skills.join(".olo-armada").exists()));
        }
        if fs::symlink_metadata(at).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(at).unwrap();
        } else {
            let _ = fs::remove_file(at);
        }
        fs::rename(&aside, at).unwrap();
    };
    let cut_short = |at: &Path| skill(at, "on");
    let (draft, objects) = (host.saved("draft", "one"), host.dir.join("state/skills/objects"));
    refused("cut short", &draft, &cut_short);
    refused("cut short, another revision of it", &host.saved("draft", "two"), &cut_short);
    refused("cut short, an older revision of the skill given", &host.saved("notes", "one"), &cut_short);
    refused("no SKILL.md", &draft, &|at| write(&at.join("extra.txt"), "extra"));
    refused("SKILL.md a folder", &draft, &|at| fs::create_dir_all(at.join("SKILL.md")).unwrap());
    refused("SKILL.md a link", &draft, &|at| {
        skill(at, "one");
        fs::remove_file(at.join("SKILL.md")).unwrap();
        symlink(aside.join("SKILL.md"), at.join("SKILL.md")).unwrap();
    });
    refused("SKILL.md too large", &draft, &|at| {
        skill(at, "one");
        fs::File::create(at.join("SKILL.md")).unwrap().set_len(4 * 1024 * 1024 + 1).unwrap();
    });
    refused("a file", &draft, &|at| write(at, "a file"));
    refused("a link", &draft, &|at| symlink(&aside, at).unwrap());
    refused("its revision a link", draft.parent().unwrap(), &|at| symlink(&aside, at).unwrap());
    let mended = host.start();
    if mended != Ok(found(&[("notes", "two")])) {
        wrong.borrow_mut().push(format!("the store mended: {mended:?}"));
    }

    // With no skill to give, only the older folder says there was a store.
    host.remove("notes");
    refused("no store", &objects, &|_| {});
    refused("the store a link to nothing", &objects, &|at| symlink("nowhere", at).unwrap());
    older(&[]);
    fs::create_dir(skills.join("draft")).unwrap();
    fs::rename(&objects, &aside).unwrap();
    let none = host.start();
    if none != Ok(vec![]) || skills.join(".olo-armada").exists() {
        wrong.borrow_mut().push(format!("no store, and no skill in the folder: {none:?}"));
    }
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An editor saves the copy of a skill taken away while a start takes the
/// folder over: what it saved is the agent's, and stays in use.
#[test]
fn an_edit_saved_during_the_takeover_stays_in_use() {
    let host = Host::new();
    host.import("old");
    host.remove("old");
    let skills = host.rules().unwrap().join(".agents/skills");
    let file = skills.join("old/SKILL.md");
    write(&skills.join(".olo-armada"), "");
    write(&file, "one");
    let given = host.start_while("before old/SKILL.md", move || {
        write(&file.with_file_name("SKILL.md.new"), "an edit");
        fs::rename(file.with_file_name("SKILL.md.new"), &file).unwrap();
    });
    assert_eq!(given, Ok(found(&[("old", "an edit"), ("notes", "one")])), "{:?}", all_in(&skills));
    assert!(!skills.join(".olo-armada").exists(), "the folder wasn't taken over");
}

/// Once the agent has replaced the older release's marker or written in it,
/// or moved the folder of skills, all of it is the agent's own: a start
/// that was taking it over goes no further, and gives back what it had just
/// renamed.
#[test]
fn a_folder_changed_during_the_takeover_is_the_agents_from_then_on() {
    let host = Host::new();
    for name in ["draft", "old"] {
        host.import(name);
        host.remove(name);
    }
    let agents = host.rules().unwrap().join(".agents");
    let skills = agents.join("skills");
    let mut wrong = vec![];
    // Each with the skills already taken over by then.
    for (when, gone) in [
        ("before notes/SKILL.md", vec![]),
        ("after notes/SKILL.md", vec![]),
        ("before old/SKILL.md", vec!["notes"]),
        ("after old/SKILL.md", vec!["notes"]),
        ("before skills/.olo-armada", vec!["notes", "old"]),
        ("after skills/.olo-armada", vec!["notes", "old"]),
    ] {
        for change in ["another file", "another empty file", "a folder", "written in", "moved"] {
            let _ = fs::remove_dir_all(&agents);
            let marker = skills.join(".olo-armada");
            write(&marker, "");
            // (An edited copy of a skill taken away: it stays.)
            for (name, text) in [("draft", "mine"), ("notes", "one"), ("old", "one")] {
                write(&skills.join(name).join("SKILL.md"), text);
            }
            let mut open = fs::OpenOptions::new().write(true).open(&marker).unwrap();
            let (within, moved, at) = (skills.clone(), agents.join("moved"), marker.clone());
            let given = host.start_while(when, move || match change {
                "written in" => open.write_all(b"a plan").unwrap(),
                "moved" => {
                    fs::rename(&within, &moved).unwrap();
                    write(&within.join("new/SKILL.md"), "new");
                }
                "a folder" => {
                    let _ = fs::remove_file(&at);
                    write(&at.join("plan.txt"), "a plan");
                }
                file => {
                    write(&within.join("new"), if file == "another file" { "a plan" } else { "" });
                    fs::rename(within.join("new"), &at).unwrap();
                }
            });
            let left: Vec<_> = [("draft", "mine"), ("notes", "one"), ("old", "one")].into_iter().filter(|(name, _)| !gone.contains(name)).collect();
            let (now, used) = match change {
                "moved" => (agents.join("moved"), vec![("new", "new")]),
                _ => (skills.clone(), left.clone()),
            };
            let plan = match change {
                "a folder" => read(now.join(".olo-armada/plan.txt")),
                _ => read(now.join(".olo-armada")),
            };
            let as_left = plan == if matches!(change, "moved" | "another empty file") { "" } else { "a plan" };
            if given != Ok(found(&[&used[..], &[("notes", "one")]].concat())) || skills_in(&now) != found(&left) || !as_left {
                wrong.push(format!("{change}, {when}: given {given:?}, in use there {:?}, the marker: {plan:?}", skills_in(&now)));
            }
        }
    }
    assert!(wrong.is_empty(), "{} of 30: {wrong:#?}", wrong.len());
}

/// An agent moves the folder of a skill to keep its edit of it, while a
/// start takes the older release's folder over: the skill stays in use by
/// its new name, and so does another made by the old one.
#[test]
fn a_skill_moved_during_the_takeover_stays_in_use() {
    let host = Host::new();
    host.import("old");
    host.remove("old");
    let skills = host.rules().unwrap().join(".agents/skills");
    let mut wrong = vec![];
    for when in ["before notes/SKILL.md", "after notes/SKILL.md"] {
        let _ = fs::remove_dir_all(&skills);
        write(&skills.join(".olo-armada"), "");
        write(&skills.join("notes/SKILL.md"), "mine");
        write(&skills.join("old/SKILL.md"), "one");
        let within = skills.clone();
        let given = host.start_while(when, move || {
            fs::rename(within.join("notes"), within.join("personal")).unwrap();
            write(&within.join("notes/SKILL.md"), "new");
        });
        if given != Ok(found(&[("notes", "new"), ("personal", "mine"), ("notes", "one")])) || skills.join(".olo-armada").exists() {
            wrong.push(format!("{when}: {given:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Only an older release's empty file is its marker. Anything else with
/// that name is the agent's own, and so are the skills beside it.
#[test]
fn what_is_named_like_the_older_marker_is_the_agents_own() {
    let host = Host::new();
    let skills = host.rules().unwrap().join(".agents/skills");
    let at = skills.join(".olo-armada");
    write(&skills.join("notes/SKILL.md"), "one");
    for own in ["folder", "pipe", "link", "a line\n"] {
        match own {
            "folder" => write(&at.join("plan.txt"), "a plan"),
            "pipe" => pipe(&at),
            "link" => symlink("/dev/null", &at).unwrap(),
            text => write(&at, text),
        }
        let was = all_in(&skills);
        assert_eq!(host.start(), Ok(found(&[("notes", "one"), ("notes", "one")])), "{own:?}");
        assert_eq!(all_in(&skills), was, "{own:?}: a start changed what is there");
        fs::rename(&at, host.dir.join(format!("was-{}", new_id()))).unwrap();
    }
}

/// A run's copies are its own: whole, and closed to writing, so an agent
/// that means to keep a change there is told it can't. They go with the
/// run, also where the agent opened them to writing, and nothing a link of
/// its leads to is touched. So do those of a run no daemon ended. With no
/// skill to be given, no folder is.
#[test]
fn a_run_has_copies_of_its_own_and_they_go_with_it() {
    let host = Host::new();
    let folder = host.begin().unwrap().pop().unwrap();
    let run = host.eng.endpoints.get("site", "qa").unwrap().run.clone();
    assert_eq!(folder, run.join("skills"));
    let notes = folder.join(".agents/skills/notes");
    assert_eq!(["SKILL.md", "extra.txt", "scripts/run.sh"].map(|f| (read(notes.join(f)), mode(notes.join(f)))), [("one".into(), 0o400), ("extra".into(), 0o400), ("run".into(), 0o500)]);
    assert_eq!(["", ".agents", ".agents/skills", ".agents/skills/notes", ".agents/skills/notes/scripts"].map(|f| mode(folder.join(f))), [0o500; 5]);

    let outside = host.dir.join("outside");
    write(&outside.join("closed/plan.txt"), "a person's");
    set_mode(&outside.join("closed"), 0o500);
    set_mode(&notes, 0o700);
    symlink(&outside, notes.join("link")).unwrap();
    host.stop();
    assert!(!run.exists(), "the run's folder was left");

    // (One folder's name isn't UTF-8.)
    let stale = run.with_file_name("00c0ffee00c0ffee");
    let raw = stale.join("skills/.agents/skills/notes").join(OsStr::from_bytes(b"\xff"));
    write(&raw.join("file"), "one");
    symlink(&outside, stale.join("skills/link")).unwrap();
    let closed: Vec<_> = raw.ancestors().take_while(|folder| **folder != stale).collect();
    for folder in &closed {
        set_mode(folder, 0o500);
    }
    host.eng.endpoints.remove_stale();
    let left = stale.exists();
    if left {
        for folder in closed.iter().rev() {
            set_mode(folder, 0o700);
        }
    }
    let open = mode(outside.join("closed"));
    set_mode(&outside.join("closed"), 0o700);
    assert!(!left, "the folder of a run no daemon ended was left");
    assert_eq!((open, read(outside.join("closed/plan.txt"))), (0o500, "a person's".into()), "changed through a link");

    host.remove("notes");
    assert_eq!(host.begin().unwrap(), [host.rules().unwrap()]);
    host.stop();
}

/// Where the daemon was given its folders by a path from where it runs, an
/// agent, which runs elsewhere, is given its rules and its skills by whole
/// paths. A run the daemon before made by such a path ends without taking
/// the daemon's own mark from the folder that new runs are made in.
#[test]
fn an_agents_folders_are_given_by_whole_paths() {
    // (In a process of its own: every thread of one shares where it runs.)
    if !alone("rules_folder::an_agents_folders_are_given_by_whole_paths") {
        return;
    }
    let base = short_test_dir("rel");
    std::env::set_current_dir(&*base).unwrap();
    private(Path::new("run"));
    let eng = ArmadaEngine::open_in("state".into(), "armadad.sock".into(), "home".into(), "olo-agent-armada".into(), "run".into()).unwrap();
    let here = std::env::current_dir().unwrap();
    let host = Host::of(eng, here.clone(), None);
    let folders = host.begin().unwrap();
    let from_the_agents = |folder: &PathBuf| here.join("work").join(folder);
    let found = [from_the_agents(&folders[0]).join("AGENTS.md").is_file(), from_the_agents(&folders[1]).join(".agents/skills/notes/SKILL.md").is_file()];
    assert_eq!((folders.len(), found), (2, [true; 2]), "{folders:?}");
    host.stop();

    let (root, name) = (Path::new("run/olo-armada"), "00c0ffee00c0ffee");
    let (dir, run) = (root.join("e").join(name), root.join("r").join(name));
    private(&dir);
    private(&run);
    let [daemon_fd, keys_fd] = ["d.sock", "k.sock"].map(|name| UnixListener::bind(dir.join(name)).unwrap().into_raw_fd());
    let agent_id = host.eng.db.get_agent("site", "qa").unwrap().agent_id;
    let handed = crate::endpoints::EndpointHandoff { tree_id: "site".into(), handle: "qa".into(), agent_id, spawn: 1, dir, run: run.clone(), daemon_fd, keys_fd, supervisor_fd: -1 };
    // SAFETY: the descriptors are this test's, handed over as a build's are.
    unsafe { host.eng.endpoints.adopt(&host.eng, &handed) }.expect("the run wasn't taken up");
    host.eng.endpoints.retire("site", "qa");
    assert_eq!((run.exists(), root.join("owner").exists()), (false, true), "the run's folder, and the daemon's mark");
}

fn watched_run(eng: &Arc<ArmadaEngine>, handle: &str) -> Arc<crate::endpoints::Endpoint> {
    let manifest = AgentManifest::minimal("t", handle, CliKind::Command, "/srv/t");
    assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest, start_now: false } }).ok);
    let id = eng.db.get_agent("t", handle).unwrap().agent_id;
    open_watched(eng, "t", handle, &id)
}

#[test]
fn a_second_removal_before_the_replacement_folder_is_watched_cannot_lose_a_socket() {
    let (eng, dir) = test_engine();
    let ep = watched_run(&eng, "a");
    // Remove any socket the daemon has already published by the time
    // it asks inotify for the new folder.
    *eng.endpoints.before_socket_watch.lock().unwrap() = Some(Box::new(|dir| match fs::remove_file(dir.join("d.sock")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }));
    fs::rename(&ep.dir, dir.join("gone")).unwrap();
    until_watched(&eng, "replacement sockets", 10, &|| !eng.db.list_events_since("t", 0, &[EventKind::SocketsRemade], 1).unwrap().is_empty());
    std::os::unix::net::UnixStream::connect(ep.daemon_socket()).expect("the replacement daemon socket is gone");
    fs::remove_file(ep.keys_socket()).unwrap();
    until_watched(&eng, "the next replacement", 10, &|| std::os::unix::net::UnixStream::connect(ep.keys_socket()).is_ok());
}

#[test]
fn the_next_run_retries_a_refused_folder_watch_and_recovers_a_missed_removal() {
    let (eng, _dir) = test_engine();
    let _first = watched_run(&eng, "first");
    *eng.endpoints.before_socket_watch.lock().unwrap() = Some(Box::new(|_| Err(std::io::Error::from_raw_os_error(libc::ENOSPC))));
    let ep = watched_run(&eng, "second");
    std::os::unix::net::UnixStream::connect(ep.keys_socket()).unwrap();
    fs::remove_file(ep.daemon_socket()).unwrap();
    let _next = watched_run(&eng, "third");
    until_watched(&eng, "the removal missed while inotify had no watches", 10, &|| std::os::unix::net::UnixStream::connect(ep.daemon_socket()).is_ok());
    fs::remove_file(ep.keys_socket()).unwrap();
    until_watched(&eng, "a removal after the watch returned", 10, &|| std::os::unix::net::UnixStream::connect(ep.keys_socket()).is_ok());
    assert!(ep.cut_off().is_none());
}

/// A run that a daemon before made by a path from where it runs keeps its
/// sockets where the whole path is too long for one: a socket that is gone
/// is made again, and answers where the run looks for it.
#[test]
fn a_socket_is_made_again_where_its_whole_path_is_too_long() {
    // (In a process of its own: every thread of one shares where it runs.)
    if !alone("rules_folder::a_socket_is_made_again_where_its_whole_path_is_too_long") {
        return;
    }
    let base = short_test_dir("long");
    let far = base.join("f".repeat(90));
    private(&far);
    std::env::set_current_dir(&far).unwrap();
    let name = "00c0ffee00c0ffee";
    let [dir, run] = ["e", "r"].map(|side| Path::new("run/olo-armada").join(side).join(name));
    private(&dir);
    private(&run);
    let eng = ArmadaEngine::open_in("state".into(), "armadad.sock".into(), "home".into(), "olo-agent-armada".into(), "run".into()).unwrap();
    let [daemon_fd, keys_fd] = ["d.sock", "k.sock"].map(|name| UnixListener::bind(dir.join(name)).unwrap().into_raw_fd());
    let gone = dir.join("d.sock");
    fs::remove_file(&gone).unwrap();
    let handed = crate::endpoints::EndpointHandoff { tree_id: "site".into(), handle: "qa".into(), agent_id: new_id(), spawn: 1, dir, run, daemon_fd, keys_fd, supervisor_fd: -1 };
    // SAFETY: the descriptors are this test's, handed over as a build's are.
    let ep = unsafe { eng.endpoints.adopt(&eng, &handed) }.expect("the run wasn't taken up");
    assert_eq!(eng.endpoints.mend(&eng, &ep), crate::endpoints::Mended::Remade { replaced: false, seen: None });
    assert_eq!(mode(&gone), 0o600);
    std::os::unix::net::UnixStream::connect(&gone).expect("nothing answers there");
}

/// Where the path of its run's folder can't be passed to a program, an
/// agent with a skill to be given isn't started without it. One with none
/// is started.
#[test]
fn skills_that_cant_be_named_to_the_program_refuse_the_start() {
    let dir = short_test_dir("raw");
    // (As long as `run`, which there is room for.)
    let run = dir.join(OsStr::from_bytes(b"r\xffn"));
    private(&run);
    let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), run.clone()).unwrap();
    assert_eq!(eng.endpoints.root(), Ok(&*run.join("olo-armada")));
    let host = Host::of(eng, dir.to_path_buf(), Some(dir));
    assert!(host.start().is_err(), "started without its skill, and nothing said");
    host.remove("notes");
    assert_eq!(host.start(), Ok(vec![]));
}

/// Where the path of its rules folder can't be passed to a program, an
/// agent is told its rules with its first message, and is given no folder
/// that isn't there.
#[test]
fn rules_that_cant_be_named_to_the_program_go_with_the_first_message() {
    // (In a process of its own: every thread of one shares where it runs.)
    if !alone("rules_folder::rules_that_cant_be_named_to_the_program_go_with_the_first_message") {
        return;
    }
    let base = short_test_dir("cwd");
    let (here, run) = (base.join(OsStr::from_bytes(b"\xff")), base.join("run"));
    private(&here);
    private(&run);
    std::env::set_current_dir(&here).unwrap();
    let eng = ArmadaEngine::open_in("state".into(), base.join("armadad.sock"), base.join("home"), "olo-agent-armada".into(), run.clone()).unwrap();
    let host = Host::of(eng, base.to_path_buf(), None);
    let mut row = host.eng.db.all_skills().unwrap().pop().unwrap();
    let saved = here.join("state/skills/objects").join(&row.revision);
    let other = base.join("\u{fffd}/state/skills/objects").join(&row.revision).join("notes/SKILL.md");
    write(&other, "another installation");
    fs::remove_dir_all(base.join("work/source")).unwrap();
    for legacy in [false, true] {
        if legacy {
            // An earlier daemon kept the display name alongside the original bytes.
            row.copies[0].folder = saved.to_string_lossy().into_owned();
            host.eng.db.save_integration(&row.id, &row.projects, "skill", &row.name, Some(&row)).unwrap();
            host.eng.migrate_skills().unwrap();
        }
        let kept = host.eng.db.all_skills().unwrap().pop().unwrap();
        assert_eq!(kept.copies[0].folder_bytes.as_deref(), Some(saved.as_os_str().as_bytes()));
        assert_eq!(kept.copies[0].folder, url::Url::from_file_path(&saved).unwrap().as_str());
        let folders = host.begin().unwrap();
        let skills: Vec<_> = folders.iter().flat_map(|path| skills_in(&path.join(".agents/skills"))).collect();
        let due = host.eng.with_run(&("site".into(), "qa".into()), |run| run.rules_due);
        host.stop();
        assert!(due && folders.len() == 1 && folders[0].starts_with(&run), "due with its first message: {due}, given: {folders:?}");
        assert_eq!(skills, found(&[("notes", "one")]));
        assert_eq!(read(&other), "another installation");
    }
    let agent = host.eng.db.get_agent("site", "qa").unwrap().agent_id;
    assert!(!here.join("state/agents").join(agent).join("rules").exists(), "a folder was made for rules that are given another way");
}

#[test]
fn a_saved_skill_under_a_non_utf8_state_folder_never_uses_its_lossy_twin() {
    let dir = short_test_dir("raw");
    let state = dir.join(OsStr::from_bytes(b"state-\xff"));
    let run = dir.join("run");
    private(&run);
    let eng = ArmadaEngine::open_in(state.clone(), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), run.clone()).unwrap();
    let host = Host::of(eng, dir.to_path_buf(), Some(dir));
    let mut row = host.eng.db.all_skills().unwrap().pop().unwrap();
    let keep = |r: &olo_armada_proto::integrations::Installed| host.eng.db.save_integration(&r.id, &r.projects, "skill", &r.name, Some(r)).unwrap();
    let work = host.dir.join("work");
    fs::remove_dir_all(work.join("source")).unwrap();
    // Older releases saved the displayed name. A real folder can have
    // that spelling, with a different skill in it.
    let folder = state.join("skills/objects").join(&row.revision);
    row.copies[0].folder = folder.to_string_lossy().into_owned();
    row.copies[0].folder_bytes = None;
    let twin = Path::new(&row.copies[0].folder).join("notes");
    skill(&twin, "the other folder");
    row.copies[0].harnesses.extend([CliKind::Pi, CliKind::Claude]);
    keep(&row);
    host.eng.migrate_skills().unwrap();
    assert_eq!(host.start().unwrap(), found(&[("notes", "one")]));
    // A registry that stored just the URI must still select this skill.
    row.copies[0].folder = url::Url::from_file_path(&folder).unwrap().to_string();
    keep(&row);
    let held = crate::folder_brings::Held::open(&work).unwrap();
    let mut agent = host.eng.db.get_agent("site", "qa").unwrap();
    for cli in [CliKind::Pi, CliKind::Claude] {
        agent.manifest.cli = cli;
        let mut args = vec!["program".into()];
        assert!(host.eng.managed_skills(&agent, &held, [&work, &work], None, &run, &mut args).is_err(), "gave {cli:?} {args:?}");
    }
    assert_eq!(read(twin.join("SKILL.md")), "the other folder");

    // A different byte in a new copy's address cannot name this revision.
    let other = host.dir.join(OsStr::from_bytes(b"state-\xfe")).join("skills/objects").join(&row.revision);
    row.copies[0].folder_bytes = Some(other.as_os_str().as_bytes().to_vec());
    keep(&row);
    host.eng.migrate_skills().unwrap();
    assert!(host.start().unwrap().is_empty(), "the saved path disagreed with its URI");
    row.copies[0].folder_bytes = None;
    row.copies[0].folder = url::Url::from_file_path(other).unwrap().to_string();
    keep(&row);
    host.eng.migrate_skills().unwrap();
    assert!(host.start().unwrap().is_empty(), "a different state folder supplied the skill");
}

/// A conversation refused as another folder's is told by the folders a
/// person knows, not by those Armada gave its agent: its rules folder and
/// the folders of a run. The audit has every one.
#[test]
fn a_refused_conversation_isnt_told_by_armadas_own_folders() {
    let host = Host::new();
    let work = host.dir.join("work");
    let state = host.dir.join("state");
    let run = Path::new("/srv/run/olo-armada/r/00c0ffee00c0ffee");
    let ours = [state.join("agents/an-agent/rules"), run.join("skills"), run.join("mcp")];
    let theirs = [state.join("elsewhere"), state.join("agents/an-agent/files"), PathBuf::from("/srv/r/not-a-run/skills"), run.join("plans")];
    let store = host.eng.store_of(&host.eng.db.get_agent("site", "qa").unwrap().manifest);
    let mut wrong = vec![];
    for (id, folders, named) in [
        ("c-1", ours.iter().chain(&theirs).collect::<Vec<_>>(), theirs.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(" and ")),
        ("c-2", ours.iter().collect(), "another folder".into()),
    ] {
        let paths: Vec<&Path> = folders.iter().map(|f| f.as_path()).collect();
        crate::conversations::tests::agy_conversation(&store.agy(), id, &paths, &host.dir.join("staging"));
        let chosen = host.ask(Request::SessionUse { tree_id: "site".into(), handle: "qa".into(), conversation_id: Some(id.into()), conversation_cli: None });
        if chosen != Err(format!("{id} is of {named} by its record, not of {}", work.display())) {
            wrong.push(format!("chosen: {chosen:?}"));
        }

        host.eng.db.update_agent("site", "qa", |agent| agent.lineage.conversation_id = Some(id.into())).unwrap();
        host.start().unwrap();
        let said = events_of(&host.eng, EventKind::DaemonNotice).into_iter().map(|e| e.summary).rfind(|s| s.contains(id)).unwrap_or_default();
        if !said.starts_with(&format!("qa's recorded conversation {id} is of {named} by its record (")) {
            wrong.push(format!("resumed: {said:?}"));
        }
        let audited = host.eng.db.audit_details("resume_refused").into_iter().find(|d| d["conversation_id"] == id).unwrap();
        assert_eq!(audited["folders"], serde_json::json!(folders));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A folder in the place of the rules is moved aside with what is in it,
/// and what is named as an older release named its unfinished copy stays.
/// The rules are there at each start. Before v2026.12.21 that folder was
/// deleted, and so was that file.
#[test]
fn a_folder_where_the_rules_go_is_kept_and_the_rules_are_given() {
    let host = Host::new();
    let folder = host.rules().unwrap();
    let (at, part, outside) = (folder.join("AGENTS.md"), folder.join(".AGENTS.md.part"), host.dir.join("outside.txt"));
    write(&outside, "a person's");
    for way in ["file", "link", "folder"] {
        fs::remove_file(&at).unwrap();
        write(&at.join("plans/week.txt"), way);
        match way {
            "file" => write(&part, "a draft"),
            "link" => symlink(&outside, &part).unwrap(),
            _ => write(&part.join("draft.txt"), "a draft"),
        }
        let was = fs::symlink_metadata(&part).unwrap().ino();
        host.rules().unwrap_or_else(|why| panic!("{way}: {why}"));
        assert_eq!(read(&at), RULES, "{way}");
        let aside = kept(&folder, "AGENTS.md").pop().unwrap_or_else(|| panic!("{way}: the folder there is gone"));
        assert_eq!(read(aside.join("plans/week.txt")), way);
        assert_eq!(fs::symlink_metadata(&part).map(|m| m.ino()).ok(), Some(was), "{way}: what was named .AGENTS.md.part is gone");
        assert_eq!(read(&outside), "a person's");
        fs::rename(&part, host.dir.join(way)).unwrap();
    }
    assert_eq!(kept(&folder, "AGENTS.md").len(), 3);
    // An empty one holds nothing to keep.
    fs::remove_file(&at).unwrap();
    fs::create_dir(&at).unwrap();
    host.rules().unwrap();
    assert_eq!((read(&at), kept(&folder, "AGENTS.md").len()), (RULES.into(), 3));
    let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.contains(".kept-")).collect();
    names.sort();
    assert_eq!(names, ["AGENTS.md"], "a start left a file of its own behind");
}
