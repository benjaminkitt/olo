//! What each run the daemon starts is given, and the folders it keeps for each agent. There
//! is no sandbox: an agent can do whatever the host account can. Each run is started under
//! the daemon's own program as its init ([`olo_armada_pty::init`]), which keeps every
//! process of the run below it and ends them with it, and is given its own sockets
//! ([`crate::endpoints`]), runtime folder and state folder.

use std::path::{Path, PathBuf};

use crate::db::StoredAgent;
use crate::endpoints::{Endpoint, Whose, make_private_dir};
use crate::engine::{ArmadaEngine, files};

/// Where setting a host up installs the daemon.
const INSTALLED_DAEMON: &str = "/usr/local/bin/olo-armadad";

/// Remove the Include an older Armada installed, preserving other paths and comments.
pub fn without_old_keys_include(config: &str) -> String {
    without_old_keys_include_at(config, None)
}

/// Also recognize an absolute path to this account's old file.
pub fn without_old_keys_include_at(config: &str, old: Option<&Path>) -> String {
    const NAME: &str = "olo-armada-keys.conf";
    // Keep the original spelling of every argument we leave behind.
    // A line with an unfinished quote or escape is left alone.
    fn rewrite(line: &str, old: Option<&Path>) -> Option<String> {
        let body = line.trim_end_matches(['\r', '\n']);
        let unindented = body.trim_start_matches([' ', '\t']);
        let (keyword, after) = unindented.split_at_checked("Include".len())?;
        if !keyword.eq_ignore_ascii_case("Include") || !after.starts_with([' ', '\t', '=']) {
            return None;
        }
        let after = after.trim_start_matches([' ', '\t']);
        let args = after.strip_prefix('=').unwrap_or(after).trim_start_matches([' ', '\t']);
        let first = body.len() - args.len();
        let mut end = first;
        let mut kept = String::new();
        let mut removed = false;
        loop {
            let rest = body[end..].trim_start_matches([' ', '\t']);
            let start = body.len() - rest.len();
            if rest.is_empty() || rest.starts_with('#') {
                if !removed {
                    return None;
                }
                if !kept.is_empty() {
                    kept.push_str(&line[end..]);
                } else if !rest.is_empty() {
                    kept.push_str(&body[..body.len() - unindented.len()]);
                    kept.push_str(&line[start..]);
                }
                return Some(kept);
            }
            let mut word = String::new();
            let mut quote = None;
            let mut chars = rest.char_indices();
            let mut stop = body.len();
            while let Some((pos, ch)) = chars.next() {
                match ch {
                    '\\' => word.push(chars.next()?.1),
                    ch if Some(ch) == quote => quote = None,
                    '"' | '\'' if quote.is_none() => quote = Some(ch),
                    ' ' | '\t' if quote.is_none() => {
                        stop = start + pos;
                        break;
                    }
                    _ => word.push(ch),
                }
            }
            if quote.is_some() {
                return None;
            }
            let path = Path::new(&word);
            if word == NAME || word == "./olo-armada-keys.conf" || word == "~/.ssh/olo-armada-keys.conf" || Some(path) == old {
                removed = true;
            } else {
                kept.push_str(if kept.is_empty() { &body[..first] } else { &body[end..start] });
                kept.push_str(&body[start..stop]);
            }
            end = stop;
        }
    }

    let mut kept = String::with_capacity(config.len());
    let mut lines = config.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.contains(NAME)
            && let Some(changed) = rewrite(line, old)
        {
            // The installer put one empty line after its header.
            if changed.is_empty() && kept.is_empty() && matches!(lines.peek().copied(), Some("\n" | "\r\n")) {
                lines.next();
            }
            kept.push_str(&changed);
        } else {
            kept.push_str(line);
        }
    }
    kept
}

/// A folder held by its descriptor: what is read, made or put in it is in it, whatever is
/// done meanwhile to the path it was opened by, and nothing in it is followed through a link.
pub(crate) struct HeldDir(pub(crate) std::os::fd::OwnedFd);

impl HeldDir {
    pub(crate) fn open(path: &Path) -> std::io::Result<HeldDir> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
        Ok(HeldDir(dir.into()))
    }

    /// `name` as the kernel takes it: one name in this folder, never a path.
    pub(crate) fn name(name: &str) -> std::io::Result<std::ffi::CString> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        std::ffi::CString::new(name).map_err(|_| std::io::ErrorKind::InvalidInput.into())
    }

    pub(crate) fn at(&self, name: &str, flags: libc::c_int, mode: libc::mode_t) -> std::io::Result<std::os::fd::OwnedFd> {
        self.at_raw(&Self::name(name)?, flags, mode)
    }

    /// [`Self::at`], for a name as [`Self::each`] gives it: it may not be UTF-8.
    pub(crate) fn at_raw(&self, name: &std::ffi::CStr, flags: libc::c_int, mode: libc::mode_t) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        // SAFETY: a descriptor we hold, a name in it; the descriptor returned is ours alone.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, libc::c_uint::from(mode)) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: just opened, and owned by nothing else.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }

    /// The names in it, read through the descriptor held (a copy of it, which shares its
    /// open file and so how it was opened: `O_NOATIME`, where it was), never by opening it
    /// again by a path (`/proc/self/fd/N` is one), which would read it as another open file.
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        self.each(|name| {
            names.push(String::from_utf8_lossy(name.to_bytes()).into_owned());
            true
        });
        names
    }

    /// Whether `name` in it is a regular file with one link (no other name of the same file,
    /// here or anywhere), looked at where it is: a link is never followed.
    pub(crate) fn plain_file(&self, name: &str) -> bool {
        Self::name(name).is_ok_and(|c| self.plain(&c))
    }

    /// Whether everything in it is a plain file ([`Self::plain_file`]), at most `most` of them:
    /// read once, by its own names (none taken for another by its spelling), and given up at
    /// the first that isn't or the one past `most`.
    pub(crate) fn only_plain_files(&self, most: usize) -> bool {
        let mut seen = 0;
        self.each(|name| {
            seen += 1;
            seen <= most && self.plain(name)
        })
    }

    fn plain(&self, name: &std::ffi::CStr) -> bool {
        use std::os::fd::AsRawFd as _;
        // SAFETY: a descriptor we hold, a name of its, a buffer of the size asked.
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        (unsafe { libc::fstatat(self.0.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0) && st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink == 1
    }

    /// Each name in it but `.` and `..`, in turn, till `take` says no more: whether every one
    /// was read and taken.
    pub(crate) fn each(&self, mut take: impl FnMut(&std::ffi::CStr) -> bool) -> bool {
        self.try_each(|name| Ok(take(name))).unwrap_or(false)
    }

    /// Keep the reason a directory scan stopped when the caller needs a complete list.
    pub(crate) fn try_each(&self, mut take: impl FnMut(&std::ffi::CStr) -> std::io::Result<bool>) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd as _;
        // SAFETY: a descriptor we hold; the copy is the stream's, which closes it.
        let copy = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor of ours, of a folder, given to the stream.
        let dir = unsafe { libc::fdopendir(copy) };
        if dir.is_null() {
            let error = std::io::Error::last_os_error();
            // SAFETY: the copy, which no stream took.
            unsafe { libc::close(copy) };
            return Err(error);
        }
        // SAFETY: the stream just made, read till its end or till `take` says no more, then
        // closed once. (The copy shares its offset with the descriptor held: read from the
        // start each time.)
        unsafe {
            libc::rewinddir(dir);
            let all = loop {
                *libc::__errno_location() = 0;
                let entry = libc::readdir(dir);
                if entry.is_null() {
                    // (Its end, or a read that failed part way: not all of it read.)
                    break if *libc::__errno_location() == 0 { Ok(true) } else { Err(std::io::Error::last_os_error()) };
                }
                let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr());
                if name.to_bytes() != b"." && name.to_bytes() != b".." {
                    match take(name) {
                        Ok(true) => {}
                        other => break other,
                    }
                }
            };
            libc::closedir(dir);
            all
        }
    }
}

/// The folder of an agent's own an older build gave it as its `~/.ssh`.
pub(crate) const OLD_SSH: &str = "ssh";
/// An agent's rules folder, in its folder of the daemon's ([`ArmadaEngine::rules_folder`]).
pub(crate) const RULES: &str = "rules";

/// The variable naming an agent's screens' own folder, as `olo_xdg::SCREENS_STATE_ENV`
/// (which every program that finds a screen's state reads), and the one naming the
/// `XDG_STATE_HOME` it holds for (`olo_xdg::SCREENS_STATE_FOR_ENV`).
pub const SCREENS_STATE_ENV: &str = "OLO_SCREENS_STATE";
pub const SCREENS_STATE_FOR_ENV: &str = "OLO_SCREENS_STATE_FOR";

/// Where in an agent's folder its screens keep theirs: where its sandbox kept them (under
/// the folder it showed as the account's state folder), so they keep their sign-ins.
pub(crate) const OWN_SCREENS: &str = "xdg-state/olo/screens";

/// The files in `folder` (not links, not folders), each with its name as shown (`prefix`
/// and its name) and its path.
fn files_in(folder: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| (format!("{prefix}{}", e.file_name().to_string_lossy()), e.path())).collect()
}

/// The folders in `folder` (not links), each with its name.
fn subfolders(folder: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect()
}

/// Whether the file at `path` holds a private key (its first 64 KiB read, never kept or said).
fn private_key_at(path: &Path) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false };
    let mut text = Vec::new();
    let _ = file.take(64 * 1024).read_to_end(&mut text);
    olo_ssh_sign::looks_like_private_key(&String::from_utf8_lossy(&text))
}

impl ArmadaEngine {
    /// The daemon's command in the home (`~/.local/bin/olo-armadad`, which the app runs
    /// first when it signs in, and setting up writes where QUIC needs it), made as one that
    /// runs the daemon installed, where there is none (a person may have removed it).
    pub(crate) fn make_home_command(&self) {
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
        let command = self.home_dir.join(".local/bin/olo-armadad");
        let ours = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
        if std::fs::symlink_metadata(&command).is_ok() || ours.is_none() || ours != Path::new(INSTALLED_DAEMON).canonicalize().ok() {
            return;
        }
        let Some(dir) = command.parent() else { return };
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir);
        let part = dir.join(format!(".olo-armadad.{}", std::process::id()));
        let _ = std::fs::remove_file(&part);
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&part)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("#!/bin/sh\nexec {INSTALLED_DAEMON} \"$@\"\n").as_bytes()));
        if written.is_err() || std::fs::rename(&part, &command).is_err() {
            let _ = std::fs::remove_file(&part);
        }
    }

    /// The folder the daemon keeps of agent `agent_id`'s own (its state folder, where its
    /// screens keep theirs; its jobs' logs), made if it isn't there. (And an `ssh` folder an
    /// older build gave it as its `~/.ssh`, left where it is: [`Self::old_ssh_folders`].)
    pub(crate) fn agent_dir(&self, agent_id: &str, what: &str) -> Result<PathBuf, String> {
        if agent_id.is_empty() || agent_id.contains(['/', '.']) {
            return Err(format!("`{agent_id}` isn't an agent's id"));
        }
        // (Never under a state folder that is gone: made again in pieces, they outlived it,
        // as an engine test's did when an agent started as its test ended.)
        if !self.state_dir.is_dir() {
            return Err(format!("{} is gone", self.state_dir.display()));
        }
        let dir = self.state_dir.join("agents").join(agent_id).join(what);
        make_private_dir(&dir)?;
        Ok(dir)
    }

    /// Agent `agent_id`'s rules folder, `STATE/agents/ID/rules` (the daemon's, the agent's
    /// alone, 0700), with `rules` written in it again as `AGENTS.md`: Antigravity's way to
    /// them (`harness::RulesArg::Folder`). The agent may write there (it is workspace to
    /// Antigravity), so they are written at each start, and a change of the agent's lasts
    /// one run at most. A file or a link in their place is replaced, never followed. A
    /// folder there is moved aside with what is in it (`AGENTS.md.kept-ID`). By a whole
    /// path, whichever way the daemon was given its own: the agent runs in another folder.
    pub(crate) fn rules_folder(&self, agent_id: &str, rules: &str) -> Result<PathBuf, String> {
        use std::io::{ErrorKind, Write as _};
        const FILE: &str = "AGENTS.md";
        let whole = |path: &Path| std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()));
        // (Its program is given the path as text, which would name another folder. Known
        // before one is made: what comes after the state folder is text.)
        let state = whole(&self.state_dir)?;
        if state.to_str().is_none() {
            return Err(format!("{}: a path that isn't UTF-8 can't be given to the agent's program", state.display()));
        }
        let path = whole(&self.agent_dir(agent_id, RULES)?)?;
        let part = format!(".{FILE}.{}", olo_armada_proto::new_id());
        let place = |dir: &HeldDir| {
            // (A file is never renamed over a folder, an empty one either. One made again
            // each time it is moved is given up on.)
            let mut tries = 0..8;
            loop {
                match files::rename_at(dir, &part, FILE, false) {
                    Err(e) if e.kind() == ErrorKind::IsADirectory && tries.next().is_some() => {}
                    done => return done,
                }
                match files::remove_at(dir, FILE, libc::AT_REMOVEDIR) {
                    Err(e) if matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists) => {
                        files::set_aside(dir, FILE)?;
                    }
                    // (Gone, or a file by now: the next rename says.)
                    _ => {}
                }
            }
        };
        let dir = HeldDir::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let made = dir.at(&part, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600).map(std::fs::File::from);
        let done = made.and_then(|mut file| {
            let done = file.write_all(rules.as_bytes()).and_then(|()| place(&dir));
            if done.is_err() {
                files::unlink(&dir, &part);
            }
            done
        });
        done.map_err(|e| format!("{}: {e}", path.join(FILE).display()))?;
        Ok(path)
    }

    /// The `~/.ssh` of its own a build before ARMADA-HOST-15 (2026-12-08) gave each agent
    /// (`STATE/agents/ID/ssh`, the account's copied into it, and what the agent put there),
    /// left where it is, unused: removed only with its agent ([`Self::forget_kept`]),
    /// never at a start, for an agent may have made a key there that a person wants. Each
    /// with its agent and the names of the private keys in it, never what is in them.
    pub fn old_ssh_folders(&self) -> Vec<olo_armada_proto::OldSshFolder> {
        let Ok(agents) = std::fs::read_dir(self.state_dir.join("agents")) else { return Vec::new() };
        let mut found: Vec<olo_armada_proto::OldSshFolder> = agents
            .flatten()
            .filter_map(|entry| {
                let folder = entry.path().join(OLD_SSH);
                std::fs::symlink_metadata(&folder).ok()?.is_dir().then_some(())?;
                let id = entry.file_name().to_string_lossy().into_owned();
                let agent = self.db.get_agent_by_id(&id).ok().map(|a| format!("{}/{}", a.manifest.tree_id, a.manifest.handle));
                // (Its files, and a folder's in it one deep, as the copy was laid.)
                let mut private_keys = Vec::new();
                for (shown, path) in files_in(&folder, "").into_iter().chain(subfolders(&folder).into_iter().flat_map(|(name, sub)| files_in(&sub, &format!("{name}/")))) {
                    if private_key_at(&path) {
                        private_keys.push(shown);
                    }
                }
                private_keys.sort();
                Some(olo_armada_proto::OldSshFolder { agent, folder: folder.to_string_lossy().into_owned(), private_keys })
            })
            .collect();
        found.sort_by(|a, b| (&a.agent, &a.folder).cmp(&(&b.agent, &b.folder)));
        found
    }

    /// What of the account's every agent can use as the account does
    /// ([`olo_armada_proto::DaemonStatus::account_secrets`]): the stores of secrets its home
    /// holds, and each private key in its `~/.ssh` by name.
    pub fn account_secrets(&self) -> Vec<String> {
        let home = &self.home_dir;
        let mut found: Vec<String> =
            [".1password", ".gnupg", ".config/op", ".bitwarden-ssh-agent.sock"].into_iter().filter(|p| std::fs::symlink_metadata(home.join(p)).is_ok()).map(|p| format!("~/{p}")).collect();
        let mut keys: Vec<String> = files_in(&home.join(".ssh"), "").into_iter().filter(|(_, path)| private_key_at(path)).map(|(name, _)| format!("~/.ssh/{name}")).collect();
        keys.sort();
        found.extend(keys);
        found
    }

    /// Each agent whose run is in a sandbox a build before ARMADA-HOST-15 made (its terminal's
    /// first process isn't an init of this kind's, [`olo_armada_pty::tree::is_agent_init`]),
    /// as `TREE/HANDLE`: in it till the agent is started again.
    pub fn old_sandboxes(&self) -> Vec<String> {
        let mut named: Vec<String> =
            self.ptys.all().into_iter().filter(|s| s.is_alive() && !olo_armada_pty::tree::is_agent_init(s.pid as i32)).map(|s| format!("{}/{}", s.tree_id, s.handle)).collect();
        named.sort();
        named
    }

    /// Each agent whose stored manifest still names folders to keep it from or to, as
    /// `TREE/HANDLE`, and each kind of a tree's that does, as `TREE kind NAME`: kept by no
    /// build since ARMADA-HOST-15 (2026-12-08), each named till it is saved without them.
    pub fn path_limits_unkept(&self) -> Vec<String> {
        let mut named: Vec<String> = self
            .db
            .list_stored_agents(None)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.manifest.policy.path_acl.names_any())
            .map(|a| format!("{}/{}", a.manifest.tree_id, a.manifest.handle))
            .collect();
        for tree in self.db.list_trees().unwrap_or_default() {
            let Ok(manifest) = self.db.get_tree(&tree.tree_id) else { continue };
            named.extend(manifest.templates.iter().filter(|t| t.policy.as_ref().is_some_and(|p| p.path_acl.names_any())).map(|t| format!("{} kind {}", manifest.tree_id, t.name)));
        }
        named.sort();
        named
    }

    /// `policy.path_acl` taken out of every stored manifest and tree kind that names it
    /// ([`Self::path_limits_unkept`]), each agent's view told again; what was named. Nothing
    /// running is started again: none of it was kept.
    pub fn remove_path_limits(&self) -> Result<Vec<String>, crate::db::DbError> {
        let mut named = Vec::new();
        for old in self.db.list_stored_agents(None)?.into_iter().filter(|a| a.manifest.policy.path_acl.names_any()) {
            let (agent, cleared) = self.db.update_agent_if(&old.manifest.tree_id, &old.manifest.handle, |agent| {
                if agent.agent_id != old.agent_id || !agent.manifest.policy.path_acl.names_any() {
                    return false;
                }
                agent.manifest.policy.path_acl = Default::default();
                true
            })?;
            if !cleared {
                continue;
            }
            named.push(format!("{}/{}", agent.manifest.tree_id, agent.manifest.handle));
            self.broadcast(olo_armada_proto::ServerPush::AgentUpdated(self.view_of(&agent)));
        }
        for tree in self.db.list_trees()? {
            // (Its agents as the agents' table has them, cleared above.)
            let Ok(mut manifest) = self.db.get_tree(&tree.tree_id) else { continue };
            let mut changed = false;
            for kind in &mut manifest.templates {
                if let Some(policy) = kind.policy.as_mut().filter(|p| p.path_acl.names_any()) {
                    policy.path_acl = Default::default();
                    named.push(format!("{} kind {}", manifest.tree_id, kind.name));
                    changed = true;
                }
            }
            if changed {
                self.db.upsert_tree(&manifest)?;
            }
        }
        named.sort();
        Ok(named)
    }

    /// Agent `agent`'s screens' own folder (`OLO_SCREENS_STATE`), where its screens keep
    /// theirs (a browser's profile and sign-ins, a title, a history: `NAME/…`), so two
    /// agents' screens of one name are two. The rest of its `XDG_STATE_HOME` is the
    /// account's, a harness's sign-in among it. None where its manifest gives it a state
    /// folder of its own (its screens keep theirs in that) or names the screens'.
    pub(crate) fn agent_screens_state(&self, agent: &StoredAgent) -> Option<PathBuf> {
        let manifest = &agent.manifest;
        let stripped = |k: &str| manifest.env_strip.iter().any(|s| s == k);
        let named = |k: &str| manifest.env.contains_key(k) || stripped(k);
        if (manifest.env.contains_key("XDG_STATE_HOME") && !stripped("XDG_STATE_HOME")) || named(SCREENS_STATE_ENV) || named(SCREENS_STATE_FOR_ENV) {
            return None;
        }
        self.agent_dir(&agent.agent_id, OWN_SCREENS).ok()
    }

    /// The environment variables naming agent `agent`'s screens' own folder
    /// (`OLO_SCREENS_STATE`, and `OLO_SCREENS_STATE_FOR` when the daemon has
    /// `XDG_STATE_HOME` and the manifest did not strip it); empty when the manifest
    /// overrides `XDG_STATE_HOME` or names the screens' folder itself.
    pub(crate) fn screens_state_env(&self, agent: &StoredAgent) -> Vec<(String, std::ffi::OsString)> {
        let Some(own) = self.agent_screens_state(agent) else { return Vec::new() };
        let mut out = vec![(SCREENS_STATE_ENV.into(), own.into_os_string())];
        if let Some(home) = std::env::var_os("XDG_STATE_HOME").filter(|_| !agent.manifest.env_strip.iter().any(|k| k == "XDG_STATE_HOME")) {
            out.push((SCREENS_STATE_FOR_ENV.into(), home));
        }
        out
    }

    /// Whose process `pid` is ([`Whose`]): the run or the agent's job it is below, known by
    /// the process the daemon started for it (a run's init, a job's), which is the daemon's
    /// child. (After the daemon has handed itself to its next build too: that build is this
    /// process, and is given each run's terminal with its init's pid.)
    pub fn whose(&self, pid: i32) -> Whose {
        let top = match olo_armada_pty::tree::below(pid, std::process::id() as i32) {
            olo_armada_pty::tree::Below::At(top) => top,
            olo_armada_pty::tree::Below::Outside => return Whose::Other,
            olo_armada_pty::tree::Below::Gone => return Whose::Gone,
        };
        // (A run or a job is known once its start has returned, a moment after its init
        // runs: a process of one that asks at once is answered that moment later.)
        let by = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            if let Some(run) = self.ptys.all().into_iter().find(|run| run.pid as i32 == top) {
                return Whose::Run { tree_id: run.tree_id.clone(), handle: run.handle.clone(), run: run.run, personal: run.personal };
            }
            if let Some((tree_id, handle)) = self.jobs.agents_job(top) {
                return Whose::Job { tree_id, handle };
            }
            if let Some((tree_id, handle, pin)) = self.source_run_of(top) {
                return Whose::Source { tree_id, handle, pin };
            }
            // (A run taken out and being ended, its init not yet reaped: said at once, not
            // waited on as one not yet known.)
            if let Some(run) = self.ending.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|run| run.pid as i32 == top && run.is_alive()) {
                return Whose::Ending { tree_id: run.tree_id.clone(), handle: run.handle.clone(), run: run.run };
            }
            // (Not an init: a person's (their job, a sign-in). An init the daemon doesn't
            // know, past that moment: a run or job it has let go of, whose processes are
            // nobody's, never a person's.)
            if !olo_armada_pty::tree::is_agent_init(top) {
                return Whose::Other;
            }
            if std::time::Instant::now() >= by {
                return Whose::Gone;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Whether `ep` is a person's terminal run (keeps its screens in the account's folder).
    pub(crate) fn is_personal_run(&self, ep: &Endpoint) -> bool {
        self.ptys.get(&ep.tree_id, &ep.handle).is_some_and(|run| olo_armada_pty::pty::same_run(run.run, ep.spawn) && run.personal)
    }

    /// The account's own screens state folder (`$XDG_STATE_HOME/olo/screens`, or
    /// `$HOME/.local/state/olo/screens`).
    pub(crate) fn account_screens_state(&self) -> PathBuf {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| self.home_dir.join(".local/state"))
            .join("olo/screens")
    }

    /// Extra `OLO_SCREENS_STATE*` variables for commands run inside `ep`'s supervisor
    /// (`run_for`, `helper_for`), ensuring even runs handed over from an older daemon keep
    /// their agent's own screens folder; empty for a person's terminal or a manifest that
    /// sets its own `XDG_STATE_HOME`.
    pub(crate) fn run_screens_env(&self, ep: &Endpoint) -> Vec<(String, String)> {
        if self.is_personal_run(ep) {
            return Vec::new();
        }
        self.db
            .get_agent_by_id(&ep.agent_id)
            .ok()
            .map_or_else(Vec::new, |agent| self.screens_state_env(&agent).into_iter().filter_map(|(key, value)| value.into_string().ok().map(|v| (key, v))).collect())
    }

    /// The folder the screens of the run whose sockets are `ep` keep theirs in, as its
    /// programs find it (`olo_xdg::screens_state_dir`'s rule, over what the run was given):
    /// its agent's own ([`Self::agent_screens_state`]), else under the state folder its
    /// manifest or the daemon gives it; a person's terminal's, the account's.
    pub(crate) fn run_screens_state(&self, ep: &Endpoint) -> PathBuf {
        let personal = self.is_personal_run(ep);
        let agent = self.db.get_agent_by_id(&ep.agent_id).ok();
        if let Some(own) = agent.as_ref().filter(|_| !personal).and_then(|agent| self.agent_screens_state(agent)) {
            return own;
        }
        // (What the run was given: its manifest's values, the daemon's own state folder.)
        let given = |k: &str| -> Option<String> {
            let manifest = agent.as_ref().map(|a| &a.manifest);
            if manifest.is_some_and(|m| m.env_strip.iter().any(|s| s == k)) {
                return None;
            }
            manifest.and_then(|m| m.env.get(k).cloned()).or_else(|| if k == "XDG_STATE_HOME" { std::env::var(k).ok() } else { None })
        };
        let named = given(SCREENS_STATE_ENV).map(PathBuf::from).filter(|p| p.is_absolute()).filter(|_| given("XDG_STATE_HOME") == given(SCREENS_STATE_FOR_ENV));
        named.unwrap_or_else(|| given("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| self.home_dir.join(".local/state")).join("olo/screens"))
    }

    /// The temporary folder as a person reads it: `~/…` for the home's.
    pub(crate) fn temp_shown(&self) -> String {
        let root = self.temp.root();
        match root.strip_prefix(std::fs::canonicalize(&self.home_dir).unwrap_or_else(|_| self.home_dir.clone())) {
            Ok(within) => format!("~/{}", within.display()),
            Err(_) => root.display().to_string(),
        }
    }

    /// The days a person chose after which what is unused in the rest of the temporary
    /// folder goes ([`crate::temp::CLEAN_DAYS_KEY`]); none where nobody has.
    pub(crate) fn temp_clean_days(&self) -> Option<u32> {
        self.db.get_meta(crate::temp::CLEAN_DAYS_KEY).ok().flatten().and_then(|d| d.parse().ok())
    }

    /// The ids of the agents whose runs are running (their temporary folders in use).
    pub(crate) fn running_agent_ids(&self) -> Vec<String> {
        let running: std::collections::HashSet<(String, String)> = self.ptys.all().into_iter().filter(|s| s.is_alive()).map(|s| (s.tree_id.clone(), s.handle.clone())).collect();
        self.db.list_stored_agents(None).unwrap_or_default().into_iter().filter(|a| running.contains(&(a.manifest.tree_id.clone(), a.manifest.handle.clone()))).map(|a| a.agent_id).collect()
    }

    /// The temporary folder as [`olo_armada_proto::wire::TempInfo`] says it, with what a clean
    /// just removed (`removed`, at ms since the epoch), else the last one's.
    pub(crate) fn temp_info(&self, removed: Option<(i64, crate::temp::CleanReport)>) -> olo_armada_proto::wire::TempInfo {
        let usage = self.temp.usage();
        let removed = removed.or_else(|| self.temp.last_clean()).map(|(at_ms, r)| olo_armada_proto::wire::TempRemoved { at_ms, files: r.files, bytes: r.bytes, folders: r.folders, cut_short: r.cut_short });
        olo_armada_proto::wire::TempInfo {
            folder: self.temp_shown(),
            refused: self.temp.refused().map(str::to_owned),
            agents_refused: self.temp.agents_refused(),
            bytes: usage.bytes,
            files: usage.files,
            at_least: usage.at_least,
            clean_days: self.temp_clean_days(),
            removed,
        }
    }

    /// `oa temp clean --days N`: the days kept, and what is unused that long removed now, for
    /// at most a minute (the rest at the next clean); one already under way, at the start or
    /// as an agent ended, is waited for. (Apart from `dispatch`, whose frame is big enough.)
    pub(crate) fn temp_clean_asked(&self, caller: &olo_armada_proto::CallerContext, days: u32, only_if_unset: bool) -> Result<olo_armada_proto::ResponseData, crate::db::DbError> {
        if only_if_unset {
            if !self.db.set_meta_if_absent(crate::temp::CLEAN_DAYS_KEY, &days.to_string())? {
                return Ok(olo_armada_proto::ResponseData::Temp(self.temp_info(None)));
            }
        } else {
            self.db.set_meta(crate::temp::CLEAN_DAYS_KEY, Some(&days.to_string()))?;
        }
        let _ = self.db.record_audit(caller.user.as_ref(), "temp_clean", "daemon", serde_json::json!({ "days": days }));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let report = loop {
            if let Some(report) = self.temp.clean(Some(days), &self.running_agent_ids(), until) {
                break Some(report);
            }
            if std::time::Instant::now() > until {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        Ok(olo_armada_proto::ResponseData::Temp(self.temp_info(report.map(|r| (olo_armada_proto::now_ms(), r)))))
    }

    /// What is old in the temporary folder looked for, on a thread of its own, where it is
    /// due ([`crate::temp::AccountTemp::clean_due`]: at the daemon's start, then as agents
    /// end, at most once an hour). Nothing runs at rest.
    pub fn clean_temp_if_due(&self) {
        if !self.temp.clean_due() {
            return;
        }
        let Some(engine) = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else { return };
        let _ = std::thread::Builder::new().name("temp-clean".into()).spawn(move || {
            let days = engine.temp_clean_days();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(600);
            if let Some(report) = engine.temp.clean(days, &engine.running_agent_ids(), until)
                && report.files + report.folders > 0
            {
                tracing::info!(files = report.files, bytes = report.bytes, folders = report.folders, "removed what was unused in the temporary folder");
            }
        });
    }

    /// The temporary folder `agent`'s run is given ([`crate::temp`]): its own in `~/tmp`, or
    /// (`personal`, a person's terminal) `~/tmp` itself. Each of [`crate::temp::TEMP_VARS`]
    /// its manifest neither sets nor takes out: a person's choice there stands. The one place
    /// a run's or a job's temporary folder is said (the daemon's own, which a person's job and
    /// the account's screens inherit, is set as it starts).
    pub(crate) fn give_temp(&self, agent: &StoredAgent, personal: bool, env: &mut std::collections::BTreeMap<String, String>) {
        let given = if personal { self.temp.account_env() } else { self.temp.agent_env(&agent.agent_id) };
        for (k, v) in given {
            if !agent.manifest.env_strip.contains(&k) {
                env.entry(k).or_insert(v);
            }
        }
    }

    /// The account's own podman service, as an agent's run, its job or a terminal is given
    /// it ([`olo_armada_proto::Containers`]): `CONTAINER_HOST` naming its socket in the
    /// daemon's own runtime folder, where the socket is there now (one look, as the run
    /// starts); a variable its manifest sets or takes out stands. Its podman is then the
    /// service's client: what it starts lives in the service, not under the run, and a run's
    /// own runtime folder holds nothing of podman's (in it, podman's pause process, its
    /// containers' monitors and its network namespaces went with the run, and the next run's
    /// podman failed: the trial of 2026-12-09). Never to an agent a person's sandbox walls:
    /// the service runs outside it. Never `DOCKER_HOST`: a host may have a Docker of its own,
    /// and an agent's `docker` is not pointed at podman behind its back.
    pub(crate) fn give_containers(&self, agent: &StoredAgent, env: &mut std::collections::BTreeMap<String, String>) {
        use olo_armada_proto::CONTAINER_HOST_ENV;
        let manifest = &agent.manifest;
        if env.contains_key(CONTAINER_HOST_ENV) || manifest.env_strip.iter().any(|k| k == CONTAINER_HOST_ENV) || walled(manifest) {
            return;
        }
        let containers = self.containers();
        if containers.on {
            env.insert(CONTAINER_HOST_ENV.into(), containers.host);
        }
    }

    /// The account's own podman service as runs are given it now ([`Self::give_containers`]):
    /// its socket in the daemon's own runtime folder (a scratch daemon's or a test's own,
    /// never the account's `/run/user/UID` unless the daemon was given that), and whether it
    /// is there.
    pub fn containers(&self) -> olo_armada_proto::Containers {
        use std::os::unix::fs::FileTypeExt as _;
        let socket = self.screens.runtime().join("podman").join("podman.sock");
        let on = std::fs::metadata(&socket).is_ok_and(|m| m.file_type().is_socket());
        olo_armada_proto::Containers { host: format!("unix://{}", socket.display()), on }
    }

    /// Agent's job `job`'s init and environment, made again for a build that starts it after
    /// the build that took it: none where its agent is no more.
    pub(crate) fn agents_job_of(&self, job: &olo_armada_proto::JobRecord) -> Option<crate::jobs::AgentsJob> {
        let handle = job.requested_by.as_deref().filter(|by| !by.starts_with('@'))?;
        let agent = self.db.get_agent(&job.tree_id, handle).ok()?;
        let init = self.agent_init.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Some(crate::jobs::AgentsJob { init, env: self.job_env(&agent) })
    }

    /// What an agent's job is run with: its agent's own variables, its programs' folders,
    /// its home and state folder, its temporary folder; none of its sockets.
    pub(crate) fn job_env(&self, agent: &StoredAgent) -> std::collections::BTreeMap<String, std::ffi::OsString> {
        let mut env = agent.manifest.env.clone();
        for k in &agent.manifest.env_strip {
            env.remove(k);
        }
        self.give_temp(agent, false, &mut env);
        self.give_containers(agent, &mut env);
        env.insert(olo_armada_proto::ENV_TREE.into(), agent.manifest.tree_id.clone());
        env.insert(olo_armada_proto::ENV_AGENT.into(), agent.manifest.handle.clone());
        env.entry("LANG".into()).or_insert_with(|| "C.UTF-8".into());
        let mut env: std::collections::BTreeMap<String, std::ffi::OsString> = env.into_iter().map(|(key, value)| (key, value.into())).collect();
        env.entry("PATH".into()).or_insert_with(|| {
            let program = if agent.manifest.cli == olo_armada_proto::CliKind::Command { None } else { self.agy_auth.find_cli_binary(agent.manifest.cli) };
            let (text, native) = crate::account_path::launch_path(&self.home_dir, program.as_deref(), None);
            native.unwrap_or_else(|| text.into())
        });
        env.insert("HOME".into(), self.home_dir.as_os_str().to_owned());
        if let Some(home) = std::env::var_os("XDG_STATE_HOME").filter(|_| !agent.manifest.env_strip.iter().any(|k| k == "XDG_STATE_HOME")) {
            env.entry("XDG_STATE_HOME".into()).or_insert(home);
        }
        env.extend(self.screens_state_env(agent));
        env
    }

    /// Where the daemon's own executable is, run first in each run as its init
    /// (`agent-init`): set by the daemon once, before anything is started. Tests leave it
    /// unset, and their workloads are run directly.
    pub fn set_agent_init(&self, exe: PathBuf) {
        self.jobs.set_terminal_init(exe.clone());
        *self.agent_init.lock().unwrap_or_else(|e| e.into_inner()) = Some(exe);
    }
}

/// Whether a sandbox a person chose walls what `manifest`'s agent runs: its harness's
/// (Codex's, its policy's or flags', as its start gives it), or its policy's, whatever the
/// harness. (What runs outside such a wall, the account's podman service among it, is not
/// given to it.)
pub(crate) fn walled(manifest: &olo_armada_proto::AgentManifest) -> bool {
    let named = manifest.policy.sandbox.as_deref().map(str::trim).is_some_and(|s| !s.is_empty() && s != "none" && s != crate::harness::CODEX_NO_SANDBOX);
    named || crate::harness::codex_sandbox_of(manifest).is_some()
}

#[cfg(test)]
mod temp_setup_tests {
    use crate::engine::tests::{ask, test_engine};
    use crate::temp::CLEAN_DAYS_KEY;
    use olo_armada_proto::{CallerContext, Request, ResponseData};

    #[test]
    fn a_temp_default_does_not_replace_a_choice_or_an_unreadable_setting() {
        let (eng, _dir) = test_engine();
        let caller = CallerContext::operator();
        let setup = || {
            let request = serde_json::from_str(r#"{"method":"temp_clean_if_unset","params":{"days":30}}"#).unwrap();
            ask(&eng, &caller, request)
        };
        assert!(matches!(setup().data, Some(ResponseData::Temp(info)) if info.clean_days == Some(30)));
        for days in [0, 7] {
            assert!(ask(&eng, &caller, Request::TempClean { days }).ok);
            assert!(matches!(setup().data, Some(ResponseData::Temp(info)) if info.clean_days == Some(days)));
        }
        let db = rusqlite::Connection::open(eng.state_dir.join("armada.db")).unwrap();
        assert_eq!(db.execute("UPDATE daemon_meta SET value=x'ff' WHERE key=?1", [CLEAN_DAYS_KEY]).unwrap(), 1);
        assert!(eng.db.get_meta(CLEAN_DAYS_KEY).is_err());
        let _ = setup();
        assert!(eng.db.get_meta(CLEAN_DAYS_KEY).is_err(), "an unreadable policy was overwritten");
    }
}
