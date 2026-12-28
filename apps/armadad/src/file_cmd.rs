//! `oa file send PATH… [--note TEXT]`: files an agent sends to the people of its tree, kept
//! on the host for them ([`olo_armada_proto::files`]). Each file is opened and read here, by the
//! agent's own `oa`, as the agent: what it can't read is refused here, and the daemon is
//! given the bytes, never a path to open.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;

use olo_armada_proto::files::{self as f, Delivery, FileAnswer, FileAsk, FileHeader, size_said};
use olo_armada_proto::{CallerContext, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity};

/// `oa file send`'s words after `send`, run: the exit code.
pub fn send(args: &[String], json: bool) -> i32 {
    let mut note = String::new();
    let mut paths = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--note" => match words.next() {
                Some(text) => note = text.clone(),
                None => {
                    eprintln!("error: --note wants its text after it");
                    return 2;
                }
            },
            other if other.starts_with("--") => {
                eprintln!("error: `{other}` isn't an option of `oa file send`");
                return 2;
            }
            path => paths.push(path.to_owned()),
        }
    }
    if paths.is_empty() {
        eprintln!("usage: oa file send PATH… [--note TEXT]");
        return 2;
    }
    let sock = match crate::server::client_socket_path() {
        Ok(sock) => sock,
        Err(why) => {
            eprintln!("error: {why}");
            return 2;
        }
    };
    let mut sent = Vec::new();
    let mut failed = false;
    for path in &paths {
        match send_one(&sock, Path::new(path), &note) {
            Ok(item) => {
                if !json {
                    println!("sent {} ({}) to the people of tree {}: item {}", item.name, size_said(item.size), item.tree_id, item.item_id);
                }
                sent.push(item);
            }
            Err(why) => {
                eprintln!("error: {path}: {why}");
                failed = true;
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&sent).unwrap_or_default());
    } else if !sent.is_empty() {
        println!("The people of the tree see it in Olo Agent Armada, and save it from there; it is kept on the host till one of them removes it, or the tree's retention_days pass.");
    }
    i32::from(failed)
}

/// The file at `path`, opened and read here, sent on the agent's socket `sock`: the item
/// the daemon kept, or why not. Nothing is asked of the daemon for a path that can't be
/// read here, or isn't a file.
pub fn send_one(sock: &Path, path: &Path, note: &str) -> Result<Delivery, String> {
    // (Opened without waiting, then looked at: a pipe's open waits for a writer, forever.)
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.is_dir() {
        return Err("a folder: send its files, or one archive of it (tar czf NAME.tar.gz FOLDER)".into());
    }
    if !meta.is_file() {
        return Err("not a file".into());
    }
    let size = meta.len();
    if size > f::DELIVERY_FILE_MAX {
        return Err(format!("a file sent is {} at most, and this one is {}", size_said(f::DELIVERY_FILE_MAX), size_said(size)));
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    sent(sock, FileAsk::Send { name, size, note: note.to_owned(), pin: None, file: false }, &mut &file, size)
}

/// `size` bytes of `bytes` sent as `ask` (a `FileAsk::Send`) on the agent's socket `sock`:
/// the item the daemon kept, or why not.
pub fn sent(sock: &Path, ask: FileAsk, bytes: &mut dyn std::io::Read, size: u64) -> Result<Delivery, String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| crate::server::connect_failed(sock, &e))?;
    let header = serde_json::to_string(&FileHeader { ask, user: None }).map_err(|e| e.to_string())?;
    stream.write_all(format!("{} {header}\n", f::FILES_HEADER).as_bytes()).map_err(|e| e.to_string())?;
    let mut answers = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let first = answer(&mut answers)?;
    if !first.ok {
        return Err(first.why());
    }
    let copied = std::io::copy(&mut bytes.take(size), &mut stream).map_err(|e| e.to_string())?;
    if copied != size {
        return Err(format!("it changed as it was read: {} of {} came", size_said(copied), size_said(size)));
    }
    let last = answer(&mut answers)?;
    match last.item {
        Some(item) if last.ok => Ok(item),
        _ => Err(last.why()),
    }
}

/// A person's files `paths` (this computer's) put in agent `handle`'s own folder for a
/// message that names them, as the app's message bar puts them: each read here and given
/// to the daemon on its own socket `sock`, one after another, for the agent of id `agent_id`
/// ([`agent_id_of`]). The names the host gave them there, or why not, those already put taken
/// away again (all or none).
pub fn put_for_message(sock: &Path, user: Option<&UserIdentity>, tree_id: &str, handle: &str, agent_id: Option<&str>, paths: &[String]) -> Result<Vec<String>, NotPut> {
    let mut names = Vec::new();
    for path in paths {
        let mut unsure = None;
        match put_one(sock, user, tree_id, handle, agent_id, Path::new(path), &mut unsure) {
            Ok(name) => names.push(name),
            Err(why) => {
                names.extend(unsure);
                return Err(NotPut { why: format!("{path}: {why}"), left: take_away(sock, &as_person(user), tree_id, handle, agent_id, names) });
            }
        }
    }
    Ok(names)
}

/// Why a message's or a press's files weren't all put in its agent's folder, and those of them
/// that may still be there.
#[derive(Debug)]
pub struct NotPut {
    pub why: String,
    pub left: Vec<String>,
}

impl NotPut {
    /// In words, for agent `handle`'s.
    pub fn said(self, tree_id: &str, handle: &str) -> String {
        format!("{}{}", self.why, left_said(tree_id, handle, &self.left))
    }
}

/// What follows why a message or a press didn't go, where files `names` of it may still be in
/// agent `handle`'s folder: which, and how to remove them.
pub fn left_said(tree_id: &str, handle: &str, names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!("\nthese may still be in {handle}'s folder: {}. `oa file pasted {tree_id} {handle}` lists what is there, and with `--rm NAME…` removes it", names.join(", "))
}

fn as_person(user: Option<&UserIdentity>) -> CallerContext {
    CallerContext { user: user.cloned(), pid: Some(std::process::id()), ..Default::default() }
}

/// The id of agent `handle`, which files put for it are for: none where the daemon says it is
/// one from before ids, which reads the name alone. Err where the id can't be told, and then
/// no file is to be put: by the name alone it could reach another agent.
pub fn agent_id_of(sock: &Path, user: Option<&UserIdentity>, tree_id: &str, handle: &str) -> Result<Option<String>, String> {
    let ask = |request: Request, what: &str| {
        let why = match crate::server::unix_rpc(sock, &RpcEnvelope { id: 4, caller: as_person(user), request }) {
            Ok(RpcReply { ok: true, data: Some(data), .. }) => return Ok(data),
            Ok(refused) => refused.error.unwrap_or_else(|| "it gave no reason".into()),
            Err(why) => why,
        };
        Err(format!("olo-armadad here didn't say {what}: {why}. Nothing was sent."))
    };
    let (its_status, its_agents) = ("its status", "which agents the project has");
    let unread = |what: &str| format!("olo-armadad's answer about {what} wasn't understood. Nothing was sent.");
    let ResponseData::DaemonStatus(status) = ask(Request::DaemonStatus, its_status)? else { return Err(unread(its_status)) };
    if !status.replies {
        return Ok(None);
    }
    let ResponseData::Agents(agents) = ask(Request::AgentList { tree_id: Some(tree_id.to_owned()), tag: None, include_screens: false }, its_agents)? else { return Err(unread(its_agents)) };
    match agents.into_iter().find(|a| a.handle == handle) {
        Some(agent) => Ok(Some(agent.agent_id)),
        None => Err(format!("project `{tree_id}` has no agent `{handle}`: `oa list --tree {tree_id}` lists those there are. Nothing was sent.")),
    }
}

/// Files `names`, put in agent `agent_id`'s folder for what then didn't go, taken away again:
/// those that may still be there ([`left_said`]). They are left where it has no id: another
/// agent can have its name by now, and files of those names of its own.
#[must_use]
pub fn take_away(sock: &Path, caller: &CallerContext, tree_id: &str, handle: &str, agent_id: Option<&str>, mut names: Vec<String>) -> Vec<String> {
    let Some(id) = agent_id else { return names };
    // (Each asked for by itself: one that isn't there refuses the whole request.)
    names.retain(|name| {
        let request = Request::PastedRemove { tree_id: tree_id.to_owned(), handle: handle.to_owned(), agent_id: Some(id.to_owned()), names: vec![name.clone()], all: false };
        match crate::server::unix_rpc(sock, &RpcEnvelope { id: 2, caller: caller.clone(), request }) {
            // (A daemon that didn't say when a removal failed lists the file still.)
            Ok(RpcReply { ok: true, data: Some(ResponseData::Pasted { files, .. }), .. }) => files.iter().any(|p| p.name == *name),
            // (Gone too with an agent that has left the project.)
            Ok(reply) => !reply.ok && !matches!(reply.error_code.as_deref(), Some("no_file" | "agent_left" | "no_agent")),
            Err(_) => true,
        }
    });
    names
}

/// The file at `path` put in `handle`'s own folder (`agent_id`: that one's alone): its name
/// there. `unsure`: that name, where it wasn't put as far as is known, and may be there.
fn put_one(sock: &Path, user: Option<&UserIdentity>, tree_id: &str, handle: &str, agent_id: Option<&str>, path: &Path, unsure: &mut Option<String>) -> Result<String, String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    let size = meta.len();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("can't reach olo-armadad at {}: {e}", sock.display()))?;
    let ask = FileAsk::Put { tree_id: tree_id.to_owned(), handle: handle.to_owned(), agent_id: agent_id.map(str::to_owned), name, size, confirms: true };
    let header = serde_json::to_string(&FileHeader { ask, user: user.cloned() }).map_err(|e| e.to_string())?;
    stream.write_all(format!("{} {header}\n", f::FILES_HEADER).as_bytes()).map_err(|e| e.to_string())?;
    let mut answers = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let first = answer(&mut answers)?;
    if !first.ok {
        return Err(first.why());
    }
    let copied = std::io::copy(&mut (&file).take(size), &mut stream).map_err(|e| e.to_string())?;
    if copied != size {
        return Err(format!("it changed as it was read: {} of {} came", size_said(copied), size_said(size)));
    }
    let last = answer(&mut answers)?;
    if !last.ok {
        return Err(last.why());
    }
    let there = last.path.ok_or("the host said no path")?;
    let there = Path::new(&there).file_name().map_or(there.clone(), |n| n.to_string_lossy().into_owned());
    // (Kept once we say we have its path.)
    if last.confirm {
        stream.write_all(format!("{}\n", f::TAKEN).as_bytes()).map_err(|e| e.to_string())?;
        *unsure = Some(there.clone());
        let kept = answer(&mut answers)?;
        if !kept.ok {
            return Err(kept.why());
        }
    }
    Ok(there)
}

fn answer(from: &mut BufReader<UnixStream>) -> Result<FileAnswer, String> {
    let mut line = String::new();
    from.by_ref().take(f::MAX_FILES_HEADER as u64).read_line(&mut line).map_err(|e| e.to_string())?;
    if line.trim().is_empty() {
        return Err("olo-armadad said nothing: is it older than `oa file`? (`oa status` says its version)".into());
    }
    serde_json::from_str(&line).map_err(|e| format!("olo-armadad's answer wasn't understood: {e}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// What the agent can't read here (a file of no one's reading, one not there, a folder, a
    /// device, a pipe) is refused by its own `oa`, at once: no connection is made to the
    /// daemon, which is never given a path.
    #[test]
    fn what_the_agent_cant_read_is_refused_without_asking_the_daemon() {
        let dir = crate::test_dir::TestDir::new("file-test");
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        let sock = dir.join("d.sock");
        let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        daemon.set_nonblocking(true).unwrap();
        let unreadable = dir.join("secret.txt");
        std::fs::write(&unreadable, "not the agent's").unwrap();
        std::fs::set_permissions(&unreadable, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        // (Where the account reads every file whatever its mode, as root does, that one says nothing.)
        let mode_holds = std::fs::File::open(&unreadable).is_err();
        let pipe = dir.join("pipe");
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path of ours.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut tried = vec![dir.join("not-there.pdf"), dir.join("folder"), PathBuf::from("/dev/null"), pipe];
        if mode_holds {
            tried.push(unreadable);
        }
        for path in tried {
            // (Each with a deadline: a pipe opened to be read waits for a writer that never comes.)
            let (said, heard) = std::sync::mpsc::channel();
            let at = sock.clone();
            let shown = path.display().to_string();
            std::thread::spawn(move || said.send(send_one(&at, &path, "").is_err()));
            assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(true), "{shown} was sent, or hung");
        }
        assert!(daemon.accept().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock), "the daemon was asked");
    }
}
