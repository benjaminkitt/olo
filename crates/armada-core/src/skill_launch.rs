//! Add only what a program reads at startup. The account, sessions and
//! the repository's own skill search paths stay with the program.
use super::*;
use crate::db::StoredAgent;
use crate::endpoints::SKILLS_DIR;
use crate::engine::{
    files::{rename_at, set_aside},
    runs::HeldDir,
};
use crate::folder_brings::{By, Held, by_fd, fits};
use crate::harness::CodexAccount;
use std::{
    collections::BTreeSet,
    io::{Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, OwnedFd},
        unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, symlink},
    },
};

const CODEX_HOME: &str = /* words */ "Choose a Codex home outside the agent’s folder. Use an absolute path to a folder with no .git entry.";
const CODEX_LINKS: &str = /* words */ "Armada couldn’t set up the Codex skill links. Check skills/olo-armada-managed in the Codex home.";
const CODEX_SETTINGS: &str = /* words */ "Armada couldn’t read the Codex settings. Check config.toml in the Codex home and the project’s .codex folder.";
const CODEX_RULES: &str = /* words */ "Check the skills.config list in the Codex settings and startup options.";

/// Makes folder `path` where nothing is there, and says whether it did.
fn private_folder(path: &Path) -> Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => return Ok(true),
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(error(CODEX_LINKS)),
        Err(_) => {}
    }
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(error(CODEX_LINKS));
    }
    Ok(false)
}

fn skill_argument(path: &Path) -> Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| error(/* words */ "The folder path isn’t valid UTF-8."))
}

fn add(argv: &mut Vec<String>, flag: &str, value: String) {
    let at = argv.iter().position(|v| v == "--").unwrap_or(argv.len());
    argv.splice(at..at, [flag.to_owned(), value]);
}

/// The empty file older releases left in the folder of skills they made in
/// an Antigravity agent's rules folder. They deleted that folder at each
/// start.
const MARKER: &str = ".olo-armada";
const FILE: &str = "SKILL.md";

/// Where in a takeover, as [`reached`] says it, and what to do there.
#[cfg(test)]
type AtARename = (String, Box<dyn FnOnce()>);

#[cfg(test)]
thread_local! {
    /// Run once by a takeover on this thread, when it gets there.
    static AT_A_RENAME: std::cell::RefCell<Option<AtARename>> = const { std::cell::RefCell::new(None) };
}

/// A takeover is `when`, "before" or "after", it renames `name` in `dir`.
#[cfg(test)]
fn reached(when: &str, dir: &HeldDir, name: &str) {
    let folder = fs::read_link(format!("/proc/self/fd/{}", dir.0.as_raw_fd())).unwrap();
    let here = format!("{when} {}/{name}", folder.file_name().unwrap().display());
    let then = AT_A_RENAME.with_borrow_mut(|at| at.take_if(|(there, _)| *there == here));
    if let Some((_, then)) = then {
        then();
    }
}

/// Folder `name` in `dir`: none where nothing is there, nor for a link or a
/// file, which is never followed.
fn folder(dir: &HeldDir, name: &str) -> io::Result<Option<HeldDir>> {
    match dir.at(name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
        Ok(fd) => Ok(Some(HeldDir(fd))),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What `name` in `dir` is, none where nothing is: never opened to read,
/// which a pipe or a device would answer to, nor followed.
fn look(dir: &HeldDir, name: &str) -> io::Result<Option<fs::Metadata>> {
    match dir.at(name, libc::O_PATH, 0) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        found => fs::File::from(found?).metadata().map(Some),
    }
}

/// Whether file `name` in `dir` is one of `saved`, by its digest. Not one
/// that is larger than a skill may be, which is never read whole, nor one
/// the account may not read, which has been changed.
fn is_of(saved: &BTreeSet<[u8; 32]>, dir: &HeldDir, name: &str) -> io::Result<bool> {
    if !look(dir, name)?.is_some_and(|m| m.is_file() && m.len() <= LIMIT as u64) {
        return Ok(false);
    }
    let mut bytes = vec![];
    match dir.at(name, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
        found => fs::File::from(found?).take(LIMIT as u64 + 1).read_to_end(&mut bytes)?,
    };
    Ok(saved.contains(&sum(&bytes)))
}

fn sum(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Claude loads more than skills from a plugin. Check its whole directory,
/// including the absence of extra hooks, each time we reuse it.
fn claude_plugin(bundle: &Path, state: &Path, manifest: &[u8], group: &[&Installed]) -> io::Result<bool> {
    let root = HeldDir::open(bundle)?;
    let Some(meta) = folder(&root, ".claude-plugin")? else { return Ok(false) };
    let Some(skills) = folder(&root, "skills")? else { return Ok(false) };
    if !root.each(|entry| matches!(entry.to_bytes(), b".claude-plugin" | b"skills")) || !meta.only_plain_files(1) || !is_of(&BTreeSet::from([sum(manifest)]), &meta, "plugin.json")? {
        return Ok(false);
    }
    let mut count = 0;
    if !skills.each(|_| {
        count += 1;
        count <= group.len()
    }) || count != group.len()
    {
        return Ok(false);
    }
    let links = by_fd(&skills.0);
    for row in group {
        if fs::read_link(links.join(&row.name))?.as_os_str() != object(state, row).as_os_str() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `name` in `dir` renamed out of use if it is `old`, asked of the name it
/// has right before and right after. If it no longer is by then, it gets its
/// name back, but never over a newer one.
fn put_aside(dir: &HeldDir, name: &str, old: impl Fn(&str) -> io::Result<bool>) -> io::Result<()> {
    #[cfg(test)]
    reached("before", dir, name);
    if !old(name)? {
        return Ok(());
    }
    let Some(kept) = set_aside(dir, name)? else { return Ok(()) };
    #[cfg(test)]
    reached("after", dir, name);
    let still = old(&kept);
    if !matches!(still, Ok(true)) {
        match rename_at(dir, &kept, name, true) {
            Err(e) if matches!(e.kind(), io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound) => {}
            done => done?,
        }
    }
    still.map(drop)
}

/// Which file or folder it is, for as long as it is held open.
fn id(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

fn id_of(dir: &HeldDir) -> io::Result<(u64, u64)> {
    fs::File::from(dir.0.try_clone()?).metadata().map(|m| id(&m))
}

/// The names in `dir` that a skill can have.
fn skill_names(dir: &HeldDir) -> io::Result<Vec<String>> {
    let mut names = vec![];
    let all = dir.each(|name| {
        names.extend(name.to_str().ok().filter(|name| valid_name(name)).map(str::to_owned));
        true
    });
    if all { Ok(names) } else { Err(io::Error::other("a folder of skills couldn't be read")) }
}

/// A skill's folder in an older release's, and the digest of every SKILL.md
/// the skill was saved with. None for one given now: its copy is renamed
/// whatever it holds.
type Older = (HeldDir, BTreeSet<[u8; 32]>);

/// Each skill that has a folder in `skills`, an older release's, and is
/// given now or was saved. An error where one saved isn't as it was: what an
/// older release put there can't be told then.
fn saved_of(skills: &HeldDir, given: &BTreeMap<&str, Files>, state: &Path) -> io::Result<BTreeMap<String, Older>> {
    let mut there = BTreeMap::new();
    for name in given.keys() {
        if let Some(dir) = folder(skills, name)? {
            there.insert(name.to_string(), (dir, BTreeSet::new()));
        }
    }
    let revisions = match fs::read_dir(state.join("skills/objects")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // The release that made the folder saved what it put there.
            for name in skill_names(skills)? {
                if let Some(dir) = folder(skills, &name)?
                    && look(&dir, FILE)?.is_some()
                {
                    return Err(e);
                }
            }
            return Ok(there);
        }
        found => found?,
    };
    for revision in revisions {
        let revision = revision?;
        let Some(id) = revision.file_name().into_string().ok().filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())) else { continue };
        let revision = HeldDir::open(&revision.path())?;
        for name in skill_names(&revision)? {
            if !there.contains_key(&name) {
                let Some(dir) = folder(skills, &name)? else { continue };
                there.insert(name.clone(), (dir, BTreeSet::new()));
            }
            let whole = |saved: HeldDir| read(Path::new(&format!("/proc/self/fd/{}", saved.0.as_raw_fd()))).ok().filter(|files| digest(files) == id);
            let mut files = folder(&revision, &name)?.and_then(whole).ok_or_else(|| io::Error::other(format!("{name}, saved as {id}, isn't as it was saved")))?;
            if !given.contains_key(&*name)
                && let (Some((_, saved)), Some((text, _))) = (there.get_mut(&name), files.remove(FILE))
            {
                saved.insert(sum(&text));
            }
        }
    }
    Ok(there)
}

/// Puts an older release's copies in rules folder `rules` out of use, once:
/// the skills `given` now are copies of the run's own. The SKILL.md of each
/// of those is renamed, and of any other that is as it was saved. The rest
/// may be the agent's own: a skill's folder it has moved meanwhile, and all
/// that is left once it has moved the folder of them or changed the marker.
/// Nothing is removed, so a program that has one of them open still writes
/// to it.
fn retire(rules: &Path, given: &BTreeMap<&str, Files>, state: &Path) -> io::Result<()> {
    let skills_now = || match folder(&HeldDir::open(rules)?, ".agents")? {
        Some(agents) => folder(&agents, "skills"),
        None => Ok(None),
    };
    let Some(skills) = skills_now()? else { return Ok(()) };
    // (Each is held while it is compared, so that nothing else can have its number.)
    let marker = match skills.at(MARKER, libc::O_PATH, 0) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => fs::File::from(found?),
    };
    let (empty, root) = (id(&marker.metadata()?), id_of(&skills)?);
    // Whether the folder of skills is still where it was, with the marker in it by this name.
    let untouched = |name: &str| -> io::Result<bool> {
        let Some(now) = skills_now()? else { return Ok(false) };
        Ok(id_of(&now)? == root && look(&now, name)?.is_some_and(|m| id(&m) == empty && m.is_file() && m.len() == 0))
    };
    if !untouched(MARKER)? {
        return Ok(());
    }
    // All known before anything changes.
    let mut there = vec![];
    for (name, (dir, saved)) in saved_of(&skills, given, state)? {
        let given = given.contains_key(&*name);
        // (With no SKILL.md, a start cut short may have renamed it: that goes on the disk too.)
        if given || look(&dir, FILE)?.is_none() || is_of(&saved, &dir, FILE)? {
            there.push((name, id_of(&dir)?, dir, saved, given));
        }
    }
    // The marker goes last, once the rest is on the disk, also what a start
    // cut short had renamed: until then the next start does it all again.
    let sync = |dir: HeldDir| fs::File::from(dir.0).sync_all();
    for (name, own, dir, saved, given) in there {
        put_aside(&dir, FILE, |file| {
            let here = untouched(MARKER)? && look(&skills, &name)?.is_some_and(|m| id(&m) == own);
            Ok(here && (given || is_of(&saved, &dir, file)?))
        })?;
        sync(dir)?;
        if !untouched(MARKER)? {
            return Ok(());
        }
    }
    put_aside(&skills, MARKER, untouched)?;
    sync(skills)
}

/// Copies of `files`, by skill, in the new folder `top`, as a program finds
/// them there: Antigravity passes over a link. They go with the run, so
/// they are closed to writing: an agent that would keep a change in them is
/// told it can't, and never loses one.
fn copy(top: &Path, files: &BTreeMap<&str, Files>) -> io::Result<()> {
    fn close(dir: &Path) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                close(&entry.path())?;
            }
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o500))
    }
    fs::DirBuilder::new().mode(0o700).create(top)?;
    for (name, files) in files {
        for (path, (bytes, exec)) in files {
            let path = top.join(".agents/skills").join(name).join(path);
            fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            let mode = if *exec { 0o500 } else { 0o400 };
            fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path)?.write_all(bytes)?;
        }
    }
    close(top)
}

/// Gives Antigravity the skills of `rows` in a folder of its run's own
/// (`run`), added to its workspace. Its rules folder `rules` is the agent's
/// to write in, and only an older release's folder of skills is put out of
/// use there.
fn agy(rules: Option<&Path>, run: &Path, rows: &[Installed], state: &Path, argv: &mut Vec<String>) -> Result<()> {
    let failed = |at: &Path, e: io::Error| {
        tracing::warn!("{}: the agent's skills couldn't be given: {e}", at.display());
        unreadable()
    };
    // All known before anything changes.
    let files = rows.iter().map(|r| Ok((r.name.as_str(), check(r, &object(state, r))?))).collect::<Result<BTreeMap<_, _>>>()?;
    let top = run.join(SKILLS_DIR);
    let whole = || top.to_str().filter(|_| top.is_absolute()).ok_or_else(|| failed(&top, io::ErrorKind::InvalidFilename.into()));
    let given = (!files.is_empty()).then(whole).transpose()?;
    if let Some(rules) = rules {
        retire(rules, &files, state).map_err(|e| failed(rules, e))?;
    }
    if let Some(given) = given {
        copy(&top, &files).map_err(|e| failed(&top, e))?;
        add(argv, "--add-dir", given.to_owned());
    }
    Ok(())
}

fn keep_rules(table: &toml::Table, rules: &mut Vec<toml::Value>) -> Result<()> {
    if let Some(entries) = table.get("skills").and_then(|v| v.get("config")) {
        rules.extend_from_slice(entries.as_array().ok_or_else(|| error(CODEX_RULES))?);
    }
    Ok(())
}

/// The folder of Codex's home the skills are linked in.
const CODEX_SKILLS: &str = "skills/olo-armada-managed";

/// What a start finds in Codex's home, all of it in the one folder that had its name.
struct InHome {
    /// Whether it has a `.git`, so is a repository's own folder, where that can be told. (A
    /// link counts, wherever it leads.)
    repository: io::Result<bool>,
    /// A link is on the way to [`CODEX_SKILLS`].
    linked: bool,
    /// [`CODEX_SKILLS`], held open, where it is there.
    skills: Option<OwnedFd>,
}

impl Default for InHome {
    fn default() -> InHome {
        InHome { repository: Ok(false), linked: false, skills: None }
    }
}

/// Looks in Codex's `home`, a path of the run's, for an agent in `cwd`.
fn in_home(cwd: &Held, home: &Path) -> io::Result<InHome> {
    // (The run goes to the skills by one path, which has to fit whole. Here it is gone in parts.)
    fits(&home.join(CODEX_SKILLS))?;
    let Some(place) = cwd.find(By::Run, home)? else { return Ok(InHome::default()) };
    // (A link by that name isn't followed: it can lead to a mount that doesn't answer.)
    let repository = cwd.has(&place, ".git");
    let (skills, linked) = cwd.find_from(By::Run, &place, Path::new(CODEX_SKILLS))?;
    Ok(InHome { repository, linked, skills: skills.map(|skills| skills.there) })
}

/// Link the selected skills in this Codex home. Give the start the paths
/// to hide, or ask it to look again if the selection changed.
fn codex(engine: &ArmadaEngine, home: &Path, found: io::Result<InHome>, revision: u64, cwd: &Path, rows: &[Installed], selected: &[Installed]) -> Result<Option<Vec<String>>> {
    let state = &engine.state_dir;
    let registry = &engine.integrations.files;
    let dir = home.join(CODEX_SKILLS);
    let links_failed = |_| error(CODEX_LINKS);
    let found = found.map_err(links_failed)?;
    if rows.is_empty() && found.skills.is_none() {
        return Ok(Some(vec![]));
    }
    if home.starts_with(cwd) || !home.is_absolute() || found.repository.map_err(links_failed)? {
        return Err(error(CODEX_HOME));
    }
    // (With none to link, nothing is made, and old links are cleared from the home the start
    // found, by what it found there, whatever has its name by now.)
    let skills = if selected.is_empty() {
        if found.linked {
            return Err(error(CODEX_LINKS));
        }
        found.skills
    } else {
        // A new repository could have taken this name since the first
        // lookup. A link counts even when its target is missing.
        match fs::symlink_metadata(home.join(".git")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(error(CODEX_LINKS)),
            Ok(_) => return Err(error(CODEX_HOME)),
        }
        fs::create_dir_all(home).map_err(links_failed)?;
        private_folder(&home.join("skills"))?;
        if private_folder(&dir)? {
            registry.lock().unwrap().folders += 1;
        }
        Some(fs::File::open(&dir).map_err(links_failed)?.into())
    };
    let gate = if let Some(fd) = &skills {
        let folder = id(&fs::metadata(by_fd(fd)).map_err(links_failed)?);
        Some(registry.lock().unwrap().linking(folder))
    } else {
        None
    };
    let _linking = gate.as_ref().map(|gate| gate.lock().unwrap());
    if registry.lock().unwrap().revision != revision {
        return Ok(None);
    }
    // Two imports of the same revision can point at the same object.
    // Use one link so an exclusion never hides the selected copy.
    let link = |r: &Installed| dir.join(format!("{}-{}", r.name, r.revision));
    let known = rows.iter().map(|r| (link(r), object(state, r))).collect::<BTreeMap<_, _>>();
    let links = skills.as_ref().map(|skills| skill_entries(&by_fd(skills))).transpose().map_err(links_failed)?;
    for entry in links.into_iter().flatten() {
        let entry = entry.map_err(links_failed)?;
        let path = entry.path();
        let dest = path.read_link().map_err(links_failed)?;
        let expected = known.get(&dir.join(entry.file_name()));
        // Older links named the state folder relative to the daemon's
        // working folder. Only replace one that names this exact revision.
        let old =
            dest.is_relative() && expected.is_some_and(|target| target.ends_with(dest.strip_prefix(".").unwrap_or(&dest)) && target.strip_prefix(state).is_ok_and(|object| dest.ends_with(object)));
        if !old && !dest.starts_with(state.join("skills/objects")) {
            return Err(error(CODEX_LINKS));
        }
        if expected != Some(&dest) {
            fs::remove_file(&path).map_err(links_failed)?;
        }
    }
    // Also exclude links a later launch in the same account might add.
    let mut disabled = vec![];
    for (path, dest) in known {
        if selected.iter().any(|r| link(r) == path) {
            let path = by_fd(skills.as_ref().ok_or_else(|| error(CODEX_LINKS))?).join(path.file_name().ok_or_else(|| error(CODEX_LINKS))?);
            if !path.exists() {
                symlink(dest, path).map_err(links_failed)?;
            }
        } else {
            disabled.push(skill_argument(&path.join("SKILL.md"))?);
        }
    }
    Ok((registry.lock().unwrap().revision == revision).then_some(disabled))
}

/// Tells Codex not to use the skills at `disabled`.
fn hide(home: &Path, cwd: &Held, disabled: Vec<String>, argv: &mut Vec<String>) -> Result<()> {
    // A second skills.config array replaces the first. Keep the user's
    // explicit rules, including those in the project's own config.
    let kept = |by, folder: &Path| {
        let mut rules = vec![];
        match CodexAccount::in_start(cwd, by, folder) {
            CodexAccount::Read(t) => keep_rules(&t, &mut rules)?,
            CodexAccount::NoFile => {}
            CodexAccount::Unreadable(_) => return Err(error(CODEX_SETTINGS)),
        }
        Ok(rules)
    };
    let marker = |parent: &Path| cwd.find(By::Daemon, &parent.join(".git")).map(|p| p.is_some()).map_err(|_| error(CODEX_SETTINGS));
    let mut found = vec![];
    let mut above = cwd.above_daemon();
    for parent in cwd.path().ancestors() {
        found.push(kept(By::Daemon, &parent.join(".codex"))?);
        if marker(parent)? {
            above = None;
            break;
        }
    }
    // For older relative paths, include settings above the daemon only
    // when a project marker puts those folders in the same project.
    if let Some(first) = above {
        for root in first.ancestors() {
            if marker(root)? {
                for parent in first.ancestors().take_while(|p| p.starts_with(root)) {
                    found.push(kept(By::Daemon, &parent.join(".codex"))?);
                }
                break;
            }
        }
    }
    found.push(kept(By::Run, home)?);
    let mut rules: Vec<_> = found.into_iter().rev().flatten().collect();
    let mut args = argv.iter().skip(1).take_while(|s| s.as_str() != "--");
    while let Some(arg) = args.next() {
        let setting = match arg.as_str() {
            "-c" | "--config" => args.next().map(String::as_str),
            s => s.strip_prefix("--config=").or_else(|| s.strip_prefix("-c")),
        };
        let Some(setting) = setting else { continue };
        if matches!(setting.split_once('=').map(|(k, _)| k.trim()), Some("skills.config" | "skills")) {
            keep_rules(&setting.parse::<toml::Table>().map_err(|_| error(CODEX_RULES))?, &mut rules)?;
        }
    }
    for path in disabled {
        rules.push(toml::Value::Table(toml::Table::from_iter([("path".into(), toml::Value::String(path)), ("enabled".into(), toml::Value::Boolean(false))])));
    }
    add(argv, "-c", format!("skills.config={}", toml::Value::Array(rules)));
    Ok(())
}

impl ArmadaEngine {
    #[cfg(test)]
    pub(in crate::engine) fn at_a_skills_rename(when: &str, then: impl FnOnce() + 'static) {
        AT_A_RENAME.set(Some((when.to_owned(), Box::new(then))));
    }

    fn skills_to_launch(&self, agent: &StoredAgent) -> Result<(Vec<Installed>, Vec<Installed>)> {
        let m = &agent.manifest;
        let all = self.db.all_skills().map_err(db)?;
        let rows: Vec<_> = all.into_iter().filter(|r| readers(r).contains(&m.cli) && valid_revision(r) && saved_here(&self.state_dir, r)).collect();
        let mut picked = BTreeMap::new();
        if !agent.lineage.is_fork && !agent.lineage.read_only_fork {
            for r in &rows {
                if r.projects.contains(&m.tree_id) {
                    picked.insert(r.name.clone(), r.clone());
                } else if r.scope == Scope::Host {
                    picked.entry(r.name.clone()).or_insert_with(|| r.clone());
                }
            }
        }
        let selected: Vec<_> = picked.into_values().collect();
        let state = &self.state_dir;
        // (Antigravity's are read once, where they are copied.)
        for row in selected.iter().filter(|_| m.cli != CliKind::Antigravity) {
            check(row, &object(state, row))?;
        }
        Ok((rows, selected))
    }

    /// `codex_home` as the daemon has it, and as the run is given it.
    pub(in crate::engine) fn managed_skills(&self, agent: &StoredAgent, cwd: &Held, codex_home: [&Path; 2], rules: Option<&Path>, run: &Path, argv: &mut Vec<String>) -> Result<()> {
        let m = &agent.manifest;
        if m.cli == CliKind::Command {
            return Ok(());
        }
        if m.cli == CliKind::Codex {
            let [home, in_run] = codex_home;
            loop {
                let before = self.integrations.files.lock().unwrap().folders;
                let found = in_home(cwd, in_run);
                cwd.lost().map_err(|_| unreadable())?;
                let registry = self.integrations.files.lock().unwrap();
                if registry.folders != before {
                    continue;
                }
                let revision = registry.revision;
                let (rows, selected) = self.skills_to_launch(agent)?;
                drop(registry);
                if let Some(hidden) = codex(self, home, found, revision, cwd.path(), &rows, &selected)? {
                    return if hidden.is_empty() { Ok(()) } else { hide(in_run, cwd, hidden, argv) };
                }
            }
        }
        cwd.lost().map_err(|_| unreadable())?;
        let _registry = self.integrations.files.lock().unwrap();
        let (_, selected) = self.skills_to_launch(agent)?;
        let state = &self.state_dir;
        match m.cli {
            CliKind::Pi => {
                for row in &selected {
                    add(argv, "--skill", skill_argument(&object(state, row))?);
                }
            }
            CliKind::Antigravity => agy(rules, run, &selected, state, argv)?,
            CliKind::Claude => {
                for scope in [Scope::Host, Scope::Project] {
                    let group: Vec<_> = selected.iter().filter(|r| r.scope == scope).collect();
                    if group.is_empty() {
                        continue;
                    }
                    let key = group.iter().map(|r| (&r.name, &r.revision)).collect::<Vec<_>>();
                    let plugin = if scope == Scope::Host { "olo-armada-global" } else { "olo-armada-project" };
                    // The links contain the state path. A bundle made with
                    // a relative path must never stand in for this one.
                    let hash = hex(Sha256::new().chain_update(state.as_os_str().as_bytes()).chain_update(serde_json::to_vec(&(plugin, key)).unwrap()).finalize());
                    let bundle = state.join("skills/bundles").join(&hash);
                    let argument = skill_argument(&bundle)?;
                    let manifest = format!(r#"{{"name":"{plugin}"}}"#);
                    if !bundle.exists() {
                        publish(&bundle, |stage| {
                            fs::create_dir(stage.join(".claude-plugin"))?;
                            fs::write(stage.join(".claude-plugin/plugin.json"), &manifest)?;
                            fs::create_dir(stage.join("skills"))?;
                            for row in &group {
                                symlink(object(state, row), stage.join("skills").join(&row.name))?;
                            }
                            Ok(())
                        })?;
                    }
                    if !claude_plugin(&bundle, state, manifest.as_bytes(), &group).unwrap_or(false) {
                        return Err(error("The saved Claude plugin has changed. Check the skills/bundles folder on the host."));
                    }
                    add(argv, "--plugin-dir", argument);
                }
            }
            CliKind::Codex | CliKind::Command => unreachable!(),
        }
        Ok(())
    }
}
