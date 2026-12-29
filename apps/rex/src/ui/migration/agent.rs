//! Install under a free name. Only an exact copy of a bundled skill can
//! change its session naming instructions.
use olo_kit_base::files::{
    Identity,
    entry::{Entry, Held, Refused, System},
};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

pub(super) const SKILL: &str = include_str!("olo-rex.md");
const NAMING: &str = include_str!("session-labels.md");

pub(super) fn instructions(name_sessions: bool) -> String {
    if name_sessions { format!("{SKILL}\n{NAMING}") } else { SKILL.to_owned() }
}

#[derive(Clone, Debug)]
pub(super) struct Target {
    pub name: String,
    pub folder: PathBuf,
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Template {
    id: Identity,
    names: bool,
    writable: bool,
}

#[derive(Debug, Clone)]
enum State {
    Vacant,
    Occupied,
    // Only this window's Install creates a receipt for Undo. A scan or
    // an update of an existing skill never grants permission to remove it.
    Installed { file: Template, made: Option<Vec<(PathBuf, u64, u64)>> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Install,
    Update,
    Undo,
}

fn plain_dir(path: &Path) -> bool {
    path.is_absolute() && path.canonicalize().is_ok_and(|p| p == path) && path.is_dir()
}

fn target(name: String, root: PathBuf) -> Target {
    let folder = root.join("skills/olo-rex");
    let state = inspect(&folder);
    Target { name, folder, state }
}

fn inspect(folder: &Path) -> State {
    let available =
        fs::symlink_metadata(folder).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) && folder.ancestors().skip(1).find(|p| fs::symlink_metadata(p).is_ok()).is_some_and(plain_dir);
    if available {
        State::Vacant
    } else if let Some(file) = entry(folder).ok().as_ref().and_then(template) {
        State::Installed { file, made: None }
    } else {
        State::Occupied
    }
}

fn template(entry: &Entry) -> Option<Template> {
    let Held::File(id) = entry.look().ok()? else { return None };
    let naming = if id.size == SKILL.len() as u64 {
        false
    } else if id.size == (SKILL.len() + 1 + NAMING.len()) as u64 {
        true
    } else {
        return None;
    };
    let file = entry.read_file().ok()?;
    let meta = file.metadata().ok()?;
    if meta.nlink() != 1 || Identity::of(&meta) != id {
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(id.size + 1).read_to_end(&mut bytes).ok()?;
    if bytes != instructions(naming).as_bytes() || entry.in_its_folder().is_err() || entry.look().ok()? != Held::File(id) {
        return None;
    }
    // SAFETY: geteuid has no preconditions.
    let writable = meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o200 != 0 && entry.may_write(&file);
    Some(Template { id, names: naming, writable })
}

pub(super) fn detect(home: &Path, claude: Option<PathBuf>, codex: Option<PathBuf>, opencode: Option<PathBuf>) -> Vec<Target> {
    let mut targets = Vec::new();
    if !plain_dir(home) {
        return targets;
    }
    let claude = claude.unwrap_or_else(|| home.join(".claude"));
    if plain_dir(&claude) {
        targets.push(target("Claude Code".into(), claude));
    }
    let mut shared = Vec::new();
    let codex = codex.unwrap_or_else(|| home.join(".codex"));
    if plain_dir(&codex) {
        if codex == home.join(".codex") {
            shared.push("Codex");
        } else {
            targets.push(target("Codex".into(), codex));
        }
    }
    if plain_dir(&home.join(".gemini")) {
        shared.push("Antigravity");
    }
    if plain_dir(&opencode.unwrap_or_else(|| home.join(".config/opencode"))) {
        shared.push("OpenCode");
    }
    if plain_dir(&home.join(".pi/agent")) {
        shared.push("Pi");
    }
    if !shared.is_empty() {
        targets.push(target(shared.join(", "), home.join(".agents")));
    }
    targets
}

fn clean(made: &[(PathBuf, u64, u64)]) {
    for (path, dev, ino) in made.iter().rev() {
        if plain_dir(path) && fs::symlink_metadata(path).is_ok_and(|m| m.dev() == *dev && m.ino() == *ino) {
            // A folder with any later additions stays.
            let _ = fs::remove_dir(path);
        }
    }
}

fn entry(folder: &Path) -> Result<Entry, String> {
    let entry = Entry::leaf(folder, "SKILL.md".as_ref()).map_err(|e| e.to_string())?;
    if entry.folder() != folder {
        return Err("The skills folder changed. Review the destination again.".into());
    }
    Ok(entry)
}

const CHANGED: &str = "The skill changed after setup. Rex left the file alone.";

impl Target {
    pub fn require_scan(&mut self) {
        self.state = State::Occupied;
    }

    pub fn installed_names(&self) -> Option<bool> {
        match &self.state {
            State::Installed { file, .. } => Some(file.names),
            _ => None,
        }
    }

    pub fn can_edit(&self) -> bool {
        match &self.state {
            State::Installed { file, .. } => file.writable,
            State::Vacant => true,
            State::Occupied => false,
        }
    }

    pub fn can_undo(&self) -> bool {
        matches!(self.state, State::Installed { made: Some(_), .. })
    }

    pub fn action(&self, names: bool) -> Option<Action> {
        match &self.state {
            State::Vacant => Some(Action::Install),
            State::Installed { file, .. } if file.names != names => file.writable.then_some(Action::Update),
            State::Installed { made: Some(_), .. } => Some(Action::Undo),
            _ => None,
        }
    }

    pub fn apply(self, action: Action, names: bool) -> Result<Self, String> {
        if self.action(names) != Some(action) {
            return Err(CHANGED.into());
        }
        match action {
            Action::Install => self.install(names),
            Action::Update => self.update(names),
            Action::Undo => self.undo(),
        }
    }

    fn install(mut self, name_sessions: bool) -> Result<Self, String> {
        const TAKEN: &str = "The skill folder is already in use. Rex left it alone.";
        if !matches!(self.state, State::Vacant) {
            return Err(TAKEN.into());
        }
        let mut made = Vec::new();
        let mut write = || -> Result<Identity, String> {
            // Only the account's shared folder, skills directory and this skill may be new.
            let dirs: Vec<_> = self.folder.ancestors().take(3).collect();
            for &dir in dirs.iter().rev() {
                if dir != self.folder && plain_dir(dir) {
                    continue;
                }
                if !dir.parent().is_some_and(plain_dir) {
                    return Err("Choose a local skills folder without symbolic links.".into());
                }
                fs::DirBuilder::new().mode(0o700).create(dir).map_err(|e| if e.kind() == std::io::ErrorKind::AlreadyExists { TAKEN.to_owned() } else { e.to_string() })?;
                let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
                if !meta.is_dir() {
                    return Err(TAKEN.into());
                }
                made.push((dir.to_owned(), meta.dev(), meta.ino()));
            }
            let entry = entry(&self.folder)?;
            let mut draft = entry.draft(0o600).map_err(|e| e.to_string())?;
            draft.file().write_all(instructions(name_sessions).as_bytes()).map_err(|e| e.to_string())?;
            let id = draft.seal(None).map_err(|e| e.to_string())?;
            entry.put_new(draft, &System).map_err(|_| "Rex couldn’t add the skill under a new name.")?;
            Ok(id)
        };
        let id = match write() {
            Ok(id) => id,
            Err(e) => {
                clean(&made);
                return Err(e);
            }
        };
        self.state = State::Installed { file: Template { id, names: name_sessions, writable: true }, made: Some(made) };
        Ok(self)
    }

    fn update(mut self, names: bool) -> Result<Self, String> {
        let State::Installed { file, .. } = &mut self.state else { return Err(CHANGED.into()) };
        let entry = entry(&self.folder)?;
        if !file.writable || file.names == names || template(&entry) != Some(*file) {
            return Err(CHANGED.into());
        }
        let mut draft = entry.draft(0o600).map_err(|e| e.to_string())?;
        draft.write(instructions(names).as_bytes()).map_err(|e| e.to_string())?;
        let id = draft.seal(None).map_err(|e| e.to_string())?;
        // A writer can change the instructions while the draft syncs.
        if template(&entry) != Some(*file) {
            return Err(CHANGED.into());
        }
        entry.replace(draft, &file.id, &System).map_err(|problem| match problem {
            Refused::Failed { error, .. } => error.to_string(),
            Refused::Unfinished { displaced, .. } => olo_kit::tr!("Couldn’t save “{}”: {}", "SKILL.md", entry.folder().join(displaced).display()),
            _ => CHANGED.to_owned(),
        })?;
        *file = Template { id, names, writable: true };
        Ok(self)
    }

    fn undo(mut self) -> Result<Self, String> {
        let State::Installed { file, made: Some(made) } = &self.state else { return Err(CHANGED.into()) };
        let entry = entry(&self.folder)?;
        if template(&entry) != Some(*file) {
            return Err(CHANGED.into());
        }
        fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        clean(made);
        self.state = inspect(&self.folder);
        Ok(self)
    }
}

#[cfg(test)]
mod tests;
