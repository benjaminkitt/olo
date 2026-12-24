//! `oa vault import` and `oa vault get --file`: an item from the person's password store
//! brought into a project's Vault whole, its attachments in parts, and an attachment read
//! back out of the Vault in parts.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};

use olo_armada_proto::{Request, ResponseData, RpcEnvelope, RpcReply, VaultFileReceiver, VaultFileRef, VaultOptions, VaultSharing};

use crate::server::{client_socket_path, unix_rpc};

/// `oa vault import TREE op://VAULT/ITEM [OPTIONS]`: every field, section, web address and
/// attachment of the item.
pub fn import(args: &[String], options: VaultOptions, json: bool) -> i32 {
    let [tree_id, op_ref, ..] = args else {
        eprintln!("error: Usage: oa vault import TREE op://VAULT/ITEM [--private] [--use ROLE]");
        return 2;
    };
    let mut options = options;
    // (Ctrl+C ends it: nothing here asks for less.)
    let mut item = match olo_armada_proto::op_cli::fetch_item(op_ref, None, &|| false) {
        Ok(Some(item)) => item,
        Ok(None) => return 1,
        Err(why) => {
            eprintln!("error: import from `op`: {why}");
            return 1;
        }
    };
    if !item.tags.is_empty() {
        options.tags = Some(std::mem::take(&mut item.tags));
    }
    let contents = match olo_armada_proto::op_cli::read_files(&item, &|| false) {
        Ok(contents) => contents.unwrap_or_default(),
        Err(why) => {
            eprintln!("error: {why}");
            return 1;
        }
    };
    let (shared, options) = if options.key_use.is_none() && options.tags.is_none() {
        (options.sharing != Some(VaultSharing::Off), None)
    } else {
        if options.sharing.is_none() && !matches!(options.key_use, Some(olo_armada_proto::VaultKeyUse::Signing(_) | olo_armada_proto::VaultKeyUse::Inactive)) {
            options.sharing = Some(VaultSharing::On);
        }
        (false, Some(options))
    };
    let sock = match client_socket_path() {
        Ok(sock) => sock,
        Err(why) => {
            eprintln!("error: {why}");
            return 2;
        }
    };
    let ask = |request| unix_rpc(&sock, &RpcEnvelope { id: 1, caller: crate::cli::local_caller(), request });
    let requests = olo_armada_proto::op_cli::whole_import(tree_id, item, &contents, shared, options);
    let release = olo_armada_proto::op_cli::uploads_drop(&requests);
    let last = requests.len();
    for (n, request) in requests.into_iter().enumerate() {
        let failed = match ask(request) {
            Ok(reply) if reply.ok && n + 1 < last => continue,
            Ok(reply) if reply.ok => match &reply.data {
                Some(ResponseData::VaultItem(_)) if json => {
                    println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
                    return 0;
                }
                Some(ResponseData::VaultItem(item)) => {
                    let sharing = if item.share == olo_armada_proto::VaultShare::Off { "unshared" } else { "shared with project agents" };
                    println!("added {} “{}” to {} ({sharing})", item.item_id, item.title, item.tree_id);
                    return 0;
                }
                _ => refused(&not_an_answer("The daemon answered something other than the item. Look for it with `oa vault list` before you import it again."), json),
            },
            Ok(reply) => refused(&reply, json),
            Err(why) => {
                eprintln!("error: {why}");
                1
            }
        };
        // (What the daemon holds of its attachments, let go of.)
        if let Some(release) = release {
            let _ = ask(release);
        }
        return failed;
    }
    0
}

/// What `oa vault get` is asked for, read whole before anything is asked of the daemon. A
/// word it doesn't know is refused, never left out: left out, what remained was often the
/// item alone, which is all of its secrets.
pub struct Get {
    tree: String,
    item: String,
    what: What,
    /// The Agent Screen a field is read for.
    screen: Option<String>,
}

enum What {
    /// Every field, with its value.
    Item,
    Field(String),
    Outline,
    File {
        file: String,
        out: Option<String>,
    },
}

impl Get {
    const USAGE: &str = "Usage: oa vault get TREE ITEM_ID [--field KEY | --outline | --file ID|NAME [--out PATH]]";

    /// `args`: what follows `oa vault get`.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        Self::read(args).map_err(|why| if why.is_empty() { Self::USAGE.to_owned() } else { format!("{why}. {}", Self::USAGE) })
    }

    fn read(args: &[String]) -> Result<Self, String> {
        let [tree, item, options @ ..] = args else { return Err(String::new()) };
        if [tree, item].iter().any(|word| word.trim().is_empty() || word.starts_with("--")) {
            return Err(String::new());
        }
        let mut given = crate::cli::options_of(options, &["--field", "--file", "--out", "--screen"], &["--outline"])?;
        if let Some((name, _)) = given.iter().find(|(name, value)| *name != "--outline" && value.trim().is_empty()) {
            return Err(format!("{name} needs a value"));
        }
        let (mut out, screen) = (given.remove("--out"), given.remove("--screen"));
        let mut asked = given.into_iter();
        let what = match (asked.next(), asked.next()) {
            (None, _) => What::Item,
            (Some((name, value)), None) => match name.as_str() {
                "--field" => What::Field(value),
                "--file" => What::File { file: value, out: out.take() },
                _ => What::Outline,
            },
            _ => return Err("Give one of --field, --file and --outline".into()),
        };
        if out.is_some() {
            return Err("--out goes with --file".into());
        }
        if screen.is_some() && !matches!(what, What::Item | What::Field(_)) {
            return Err("--screen goes with --field".into());
        }
        Ok(Self { tree: tree.clone(), item: item.clone(), what, screen })
    }

    pub fn is_file(&self) -> bool {
        matches!(self.what, What::File { .. })
    }

    /// The request that answers it. (None does for an attachment: [`get_file`].)
    pub fn request(self) -> Result<Request, String> {
        let field = match self.what {
            What::Outline => return Ok(Request::VaultOutline { tree_id: self.tree, item_id: self.item }),
            What::File { .. } => return Err(Self::USAGE.into()),
            What::Field(field) => Some(field),
            What::Item => None,
        };
        let screen_token = std::env::var("OLO_ARMADA_SCREEN_TOKEN").ok().filter(|s| !s.is_empty());
        Ok(Request::VaultRead { tree_id: self.tree, item_id: self.item, field, screen_id: self.screen, screen_token })
    }
}

/// `oa vault get TREE ITEM --file ID|NAME [--out PATH]`: the attachment's bytes as stored,
/// to PATH or to standard output (where that isn't a terminal).
pub fn get_file(get: Get, json: bool) -> i32 {
    let What::File { file, out } = get.what else {
        eprintln!("error: {}", Get::USAGE);
        return 2;
    };
    if out.is_none() && std::io::stdout().is_terminal() {
        eprintln!("error: An attachment can hold anything. Give --out PATH, or send it to a file or a program.");
        return 2;
    }
    let sock = match client_socket_path() {
        Ok(sock) => sock,
        Err(why) => {
            eprintln!("error: {why}");
            return 2;
        }
    };
    let mut receiver = VaultFileReceiver::new(&get.tree, &get.item, VaultFileRef::Named(file), None);
    while let Some(request) = receiver.asks() {
        let env = RpcEnvelope { id: 1, caller: crate::cli::local_caller(), request };
        let part = match unix_rpc(&sock, &env) {
            Ok(reply) if reply.ok => match reply.data {
                Some(ResponseData::VaultFile(part)) => part,
                _ => return refused(&not_an_answer("The daemon answered something other than the attachment."), json),
            },
            Ok(reply) => return refused(&reply, json),
            Err(why) => {
                eprintln!("error: {why}");
                return 1;
            }
        };
        if receiver.take(part).is_err() {
            return refused(&not_an_answer("The attachment came back damaged. Try again."), json);
        }
    }
    let content = receiver.whole();
    let (written, left) = match &out {
        Some(path) => write_private(Path::new(path), |file| file.write_all(&content)),
        None => (std::io::stdout().lock().write_all(&content).and_then(|()| std::io::stdout().flush()), None),
    };
    if let Err(why) = &written {
        eprintln!("error: write the attachment: {why}");
    }
    if let Some(Left { path, why }) = left {
        let what = if written.is_ok() { "The attachment is also" } else { "Some or all of the attachment may still be" };
        eprintln!("warning: {what} in {}, which could not be removed ({why}). Remove it yourself.", path.display());
    }
    if written.is_err() {
        return 1;
    }
    if let Some(path) = out
        && !json
    {
        eprintln!("Saved {} bytes to {path}.", content.len());
    }
    0
}

/// The hidden file an attachment was written to, where it couldn't be removed, and why: for
/// its owner to remove, since it may hold a key or a password.
#[derive(Debug)]
struct Left {
    path: PathBuf,
    why: std::io::Error,
}

/// A new file at `path`, readable by its owner alone (the Vault's contents are secrets), with
/// what `write` puts in it. An existing file is not replaced. The name is given to it once it
/// is all on the disk, so that a write that fails (a full disk) leaves nothing there and can
/// be tried again. Whether it was written, and with either the hidden file it was written to
/// where that is left.
fn write_private(path: &Path, write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> (std::io::Result<()>, Option<Left>) {
    use olo_files::file::Published;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Some(name) = path.file_name() else { return (Err(std::io::ErrorKind::IsADirectory.into()), None) };
    let name = name.to_string_lossy().chars().take(40).collect::<String>();
    let part = path.with_file_name(format!(".{name}.olo-part-{}", olo_armada_proto::new_id()));
    let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part) {
        Ok(file) => file,
        Err(why) => return (Err(why), None),
    };
    match write(&mut file).and_then(|()| file.sync_all()).and_then(|()| olo_files::file::publish_new(&part, path)) {
        Ok(Published::Alone) => (Ok(()), None),
        Ok(Published::Twice(why)) => (Ok(()), Some(Left { path: part, why })),
        Err(failed) => {
            let left = std::fs::remove_file(&part).err().filter(|why| why.kind() != std::io::ErrorKind::NotFound);
            (Err(failed), left.map(|why| Left { path: part, why }))
        }
    }
}

/// A reply that said it was well, and isn't the answer to what was asked.
fn not_an_answer(words: &str) -> RpcReply {
    RpcReply { id: 1, ok: false, error: Some(words.into()), error_code: Some("invalid_reply".into()), data: None }
}

/// Says why it wasn't done: the daemon's whole reply for `--json`, as any command prints it.
fn refused(reply: &RpcReply, json: bool) -> i32 {
    if json {
        println!("{}", serde_json::to_string_pretty(reply).unwrap_or_default());
    } else {
        eprintln!("error ({}): {}", reply.error_code.as_deref().unwrap_or("error"), reply.error.as_deref().unwrap_or("unknown error"));
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt as _;

    /// An attachment that couldn't be given its name, in a folder its hidden file couldn't be
    /// removed from either, isn't written for the first reason, and the hidden file is said to
    /// be left. One whose file could be removed leaves nothing, and nothing is said. (Fault:
    /// nobody was told that a key or a password was still in the folder.)
    #[test]
    fn a_failed_save_says_which_hidden_file_it_leaves() {
        // SAFETY: geteuid has no preconditions.
        assert_ne!(unsafe { libc::geteuid() }, 0, "root removes from any folder: run this as another user");
        let dir = crate::test_dir::TestDir::new("vault-left");
        let mode = |mode| std::fs::set_permissions(&*dir, std::fs::Permissions::from_mode(mode)).unwrap();
        let there = || std::fs::read_dir(&*dir).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
        let (written, left) = write_private(&dir.join("a.key"), |file| {
            file.write_all(b"a key")?;
            mode(0o500);
            Ok(())
        });
        mode(0o700);
        let left = left.expect("nothing is said to be left");
        assert_eq!((written.map_err(|why| why.kind()), left.why.kind(), vec![left.path]), (Err(ErrorKind::PermissionDenied), ErrorKind::PermissionDenied, there()));
        std::fs::remove_file(&there()[0]).unwrap();

        let (written, left) = write_private(&dir.join("a.key"), |_| Err(ErrorKind::StorageFull.into()));
        assert_eq!((written.map_err(|why| why.kind()), left.is_none(), there()), (Err(ErrorKind::StorageFull), true, Vec::new()));
    }
}
