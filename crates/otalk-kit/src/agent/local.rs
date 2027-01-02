//! Claude Code’s tabs in this account’s local Rex server. OTalk opens each
//! one itself, in a session named “otalk”, and uses no other tab. The
//! terminal in a window has its own connection. Only Open in Rex asks
//! another window to show the tab. In the Rex client it is Go to Tab.

use std::{
    collections::HashSet,
    fs::{File, OpenOptions, TryLockError},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use olo_kit::tr;
use olo_rex::HostedRex;
use olo_rex_client::{BlockInfo, ClientIdentity, ControlClient, ControlEventEnvelope, SessionSummary, SessionView};
use olo_rex_manage::open as rex;
use serde_json::{Value, json};
use tokio::{net::UnixStream, sync::mpsc::UnboundedReceiver, time::timeout};

use super::{Launch, memory::Tab, stream::Look};

const SESSION: &str = "otalk";
const SHELL: &str = "com.superlogical.terminal.shell";
const QUERY: Duration = Duration::from_secs(4);

fn offline() -> &'static str {
    tr!("Couldn’t connect to the Rex server on this computer.")
}

fn unconfirmed() -> &'static str {
    tr!("The tab may have opened. Check the “otalk” session in Rex before you try again.")
}

/// Claude Code’s installer puts the program in ~/.local/bin. The PATH of a
/// desktop can lack that folder.
pub(super) fn program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let own = olo_xdg::home_dir().map(|home| home.join(".local/bin"));
    std::env::split_paths(&path).chain(own).filter(|dir| dir.is_absolute()).map(|dir| dir.join("claude")).find(|path| executable(path))
}

fn executable(path: &Path) -> bool {
    path.to_str().is_some() && path.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0)
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Which process answers a socket.
type Identity = [u8; 32];

fn peer(stream: &UnixStream, socket: &Path) -> Result<Identity> {
    let cred = stream.peer_cred().context(offline())?;
    ensure!(cred.uid() == uid(), tr!("Use a Rex server running under your account."));
    let pid = cred.pid().filter(|pid| *pid > 0).context(offline())?;
    let started = olo_protocol::program::started(pid).ok().flatten().context(offline())?;
    let mut key = blake3::Hasher::new();
    key.update(&pid.to_le_bytes());
    key.update(&started.to_le_bytes());
    key.update(socket.as_os_str().as_encoded_bytes());
    Ok(*key.finalize().as_bytes())
}

async fn socket(start: bool) -> Result<Option<(PathBuf, UnixStream)>> {
    // A named socket is the only one, including in an isolated session. A
    // look at a saved request never starts a server.
    let named = std::env::var_os("REX_SERVER_SOCKET").filter(|s| !s.is_empty());
    ensure!(named.as_ref().is_none_or(|s| s.to_str().is_some()), offline());
    let mut paths = olo_rex_client::local_socket_candidates();
    if named.is_none() {
        paths.push(PathBuf::from(format!("/run/user/{}/rex/server.sock", uid())));
    }
    for path in paths {
        ensure!(path.is_absolute(), offline());
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(Some((path, stream))),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => (),
            Err(_) => bail!(offline()),
        }
    }
    if !start || named.is_some() {
        return Ok(None);
    }
    let path = olo_rex_client::discover_or_start_local_socket(true).await.context(offline())?;
    ensure!(path.is_absolute(), offline());
    let stream = UnixStream::connect(&path).await.context(offline())?;
    Ok(Some((path, stream)))
}

pub(super) struct Server {
    pub control: ControlClient,
    pub events: UnboundedReceiver<ControlEventEnvelope>,
    socket: PathBuf,
    identity: Identity,
}

/// Our connection to a session, and who has the tab in it.
pub(super) struct Attached {
    pub client: String,
    pub owner: Option<String>,
    pub seq: u64,
}

impl Server {
    pub async fn open(start: bool) -> Result<Option<Self>> {
        let open = async {
            let Some((socket, stream)) = socket(start).await? else { return Ok(None) };
            let identity = peer(&stream, &socket)?;
            // An app client would compete with Olo Rex Client for desktop actions.
            let client = ClientIdentity { kind: Some("other".into()), platform: Some("linux".into()), name: Some("otalk".into()), ..Default::default() };
            let (control, events) = ControlClient::connect_unix(stream, client).await.context(offline())?;
            Ok(Some(Self { control, events, socket, identity }))
        };
        timeout(2 * QUERY, open).await.context(offline())?
    }

    /// A second connection, for the contents of a terminal. Check who answers
    /// before a ticket for this server goes there.
    pub async fn stream(&self) -> Result<UnixStream> {
        let stream = timeout(QUERY, UnixStream::connect(&self.socket)).await.context(offline())?.context(offline())?;
        ensure!(peer(&stream, &self.socket)? == self.identity, offline());
        Ok(stream)
    }

    // Rex wants a session attached before it answers about its tabs, also
    // right after session.create. Only the stream takes the tab.
    async fn subscribe(&self, id: &str) -> Result<(String, SessionView, u64)> {
        let attached = self.control.session_attach(id).await.context(offline())?;
        let (client, view) = (attached.payload.client_id, attached.payload.view);
        ensure!(view.session_id == id && !client.is_empty(), offline());
        Ok((client, view, attached.seq))
    }

    /// None if the server no longer has this tab.
    pub async fn attach(&self, tab: &Tab) -> Result<Option<Attached>> {
        let sessions = self.control.session_list().await.context(offline())?.payload;
        if !sessions.iter().any(|session| session.session_id == tab.session_id) {
            return Ok(None);
        }
        let (client, view, seq) = self.subscribe(&tab.session_id).await?;
        let Some((_, _, block)) = view.find_block(&tab.block_id).filter(|(_, _, block)| terminal(block)) else { return Ok(None) };
        let owner = block.owner.clone().filter(|client| !client.is_empty());
        Ok(Some(Attached { client, owner, seq }))
    }

    /// What a new terminal can be told here. A server refuses an option that
    /// it doesn’t know, and it can be older than OTalk.
    async fn options(&self) -> Option<Value> {
        let list = self.control.block_creator_list().await.ok()?.payload;
        let shell = list.creators.into_iter().flat_map(|creator| creator.flavors).find(|flavor| flavor.flavor == SHELL)?;
        shell.options_schema?.get("properties").cloned()
    }

    async fn create(&self, title: &str, command: &[String], look: &Look, launch: &Launch) -> Result<Tab> {
        let sessions = self.control.session_list().await.context(offline())?.payload;
        let before = match existing(&sessions)? {
            Some(id) => Some(self.subscribe(id).await?.1),
            None => None,
        };
        let known = self.options().await.unwrap_or_default();
        // The request can have changed since the press. Hold its locks only
        // across the call that starts the program.
        let (dir, locks) = launch()?;
        let options = options(&dir, command, look, &known)?;
        // Leave every other client’s selected tab alone. A new session has
        // its first tab at once.
        let reply = match &before {
            Some(view) => self.control.session_new_window_with_focus(&view.session_id, Some(&label(title, view)), Some(options), false).await,
            None => self.control.session_create(Some(SESSION), Some(options)).await,
        }
        .context(unconfirmed())?;
        drop(locks);
        let tab = created(&reply.payload, &sessions, before.as_ref())?;
        if before.is_none() && self.subscribe(&tab.session_id).await.is_ok() {
            // session.create has no name for the first tab.
            let _ = timeout(Duration::from_secs(1), self.control.session_set_window_label(&tab.session_id, &tab.window_id, title)).await;
        }
        Ok(tab)
    }

    async fn close(&self, tabs: &[Tab]) -> Result<()> {
        for tab in tabs {
            if self.attach(tab).await?.is_some() {
                self.control.block_close(&tab.session_id, &tab.block_id).await.context(offline())?;
            }
        }
        Ok(())
    }
}

fn terminal(block: &BlockInfo) -> bool {
    block.creator_name == "com.superlogical.terminal" || block.flavor == SHELL
}

fn options(dir: &Path, command: &[String], look: &Look, known: &Value) -> Result<Value> {
    // The host supplies its private folder. Never fall back to the current
    // directory of a different tab when Rex cannot enter it.
    ensure!(
        dir.is_absolute() && dir.to_str().is_some() && dir.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0) && dir.canonicalize().is_ok_and(|p| p == dir),
        tr!("Check the permissions of OTalk’s own folder.")
    );
    // Rex gives a direct command its terminal. “interactive” is for commands
    // that a shell reads.
    let mut options = json!({"shell": "none", "command": command, "cwd": dir, "exit": {"on_completion": false}});
    if let Some(c) = look.colors.as_ref().filter(|_| known.get("theme").is_some()) {
        options["theme"] = json!({"foreground": c.foreground, "background": c.background, "palette": c.palette, "scheme": c.scheme});
        if let Some(cursor) = &c.cursor {
            options["theme"]["cursor"] = json!(cursor);
        }
    }
    if let Some((columns, rows, width, height)) = look.size.filter(|_| known.get("size").is_some()) {
        options["size"] = json!({"columns": columns, "rows": rows, "cell_width_px": width.max(1), "cell_height_px": height.max(1)});
    }
    Ok(options)
}

fn existing(sessions: &[SessionSummary]) -> Result<Option<&str>> {
    let mut found = sessions.iter().filter(|s| s.label == SESSION);
    let first = found.next().map(|s| s.session_id.as_str());
    ensure!(found.next().is_none(), tr!("More than one Rex session is named “otalk”. Rename one, then ask again."));
    Ok(first)
}

fn label(title: &str, view: &SessionView) -> String {
    let labels: HashSet<_> = view.windows.iter().map(|w| w.label.as_str()).collect();
    let mut names = std::iter::once(title.to_owned()).chain((2..).map(|n| format!("{title} {n}")));
    names.find(|name| !labels.contains(name.as_str())).unwrap_or_default()
}

// Use the IDs in the reply. A request that timed out may have opened a tab
// too, so never send it twice or guess by a title.
fn created(reply: &Value, sessions: &[SessionSummary], before: Option<&SessionView>) -> Result<Tab> {
    let (session, window) = match before {
        Some(view) => (view.session_id.as_str(), reply),
        None => {
            let id = reply["session_id"].as_str().context(unconfirmed())?;
            ensure!(!sessions.iter().any(|s| s.session_id == id), unconfirmed());
            (id, &reply["initial_windows"][0])
        }
    };
    let window_id = window["window_id"].as_str().context(unconfirmed())?;
    let block_id = window["block_ids"][0].as_str().context(unconfirmed())?;
    ensure!(!session.is_empty() && !window_id.is_empty() && !block_id.is_empty(), unconfirmed());
    ensure!(!before.is_some_and(|view| view.windows.iter().any(|w| w.window_id == window_id) || view.find_block(block_id).is_some()), unconfirmed());
    Ok(Tab { session_id: session.into(), window_id: window_id.into(), block_id: block_id.into() })
}

// Two apps can ask at the same time. Keep the look for the session and its
// creation together across processes. Never unlink a lock that another
// process may already have open.
async fn creation_lock(runtime: &Path) -> Result<File> {
    let lock = runtime.join(format!("olo-otalk-rex-{}.lock", uid()));
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(lock)?;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.uid() == uid() && m.nlink() == 1 && m.mode() & 0o077 == 0, tr!("Check the permissions of OTalk’s own folder."));
    let mut delay = Duration::from_millis(20);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Err(TryLockError::WouldBlock) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(250));
            }
        }
    }
}

/// Open a tab for `command`, in place of the `old` ones of this request.
pub(super) async fn create(title: &str, command: &[String], look: &Look, launch: &Launch, old: &[Tab]) -> Result<Tab> {
    let create = async {
        let _turn = timeout(QUERY, creation_lock(&olo_xdg::runtime_dir())).await.context(tr!("Another app is opening the “otalk” session. Try again."))??;
        let server = Server::open(true).await?.context(offline())?;
        // Two programs can’t go on in one conversation.
        server.close(old).await?;
        let tab = server.create(title, command, look, launch).await;
        server.control.close();
        tab
    };
    timeout(3 * QUERY, create).await.context(unconfirmed())?
}

pub(super) async fn close(tabs: &[Tab]) -> Result<()> {
    let close = async {
        let Some(server) = Server::open(false).await? else { return Ok(()) };
        let closed = server.close(tabs).await;
        server.control.close();
        closed
    };
    timeout(2 * QUERY, close).await.context(offline())?
}

/// Ask the Rex client for the tab: this process, if it is one, or the
/// client this desktop uses. Both call this computer’s server “local”.
pub(super) async fn show(tab: &Tab) -> Result<()> {
    let (session, block) = (tab.session_id.clone(), tab.block_id.clone());
    if HostedRex::runs_here() {
        return HostedRex::show_pane(&session, &block).await.map_err(anyhow::Error::msg);
    }
    let pane = rex::Request::Pane { host: "local".into(), session, block };
    // This waits for the client to take the request.
    let opened = tokio::task::spawn_blocking(move || rex::open(&pane)).await.context(offline())?;
    opened.map(|_| ()).map_err(|why| anyhow::anyhow!(why.message()))
}

#[cfg(test)]
mod tests {
    use super::{super::stream::Colors, *};
    use olo_rex_client::{LayerView, WindowView};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt as _, symlink},
        sync::Arc,
    };

    #[tokio::test]
    async fn two_windows_cannot_both_create_the_first_session() {
        let dir = tempfile::tempdir().unwrap();
        let first = creation_lock(dir.path()).await.unwrap();
        let mut second = std::pin::pin!(creation_lock(dir.path()));
        assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
        drop(first);
        let _held = timeout(Duration::from_secs(2), second).await.unwrap().unwrap();
    }

    #[test]
    fn a_launch_passes_the_request_as_it_is_and_only_what_the_server_knows() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let path = parent.join("otalk's $folder");
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let command = ["/home/rae/bin with spaces/claude", "--", "Add “$HOME”; rm -rf ~\n'quoted'"].map(str::to_owned);
        let colors = Colors { foreground: "d6deeb".into(), background: "011627".into(), cursor: None, palette: vec!["1=ef5350".into()], scheme: "dark" };
        let look = Look { size: Some((90, 30, 9, 18)), colors: Some(Arc::new(colors)) };
        let known = json!({"shell": {}, "command": {}, "cwd": {}, "exit": {}, "theme": {}, "size": {}});
        let all = options(&path, &command, &look, &known).unwrap();
        assert_eq!((&all["command"], &all["cwd"], &all["shell"]), (&json!(command), &json!(path), &json!("none")));
        assert!(all.get("interactive").is_none());
        assert_eq!(all["size"], json!({"columns": 90, "rows": 30, "cell_width_px": 9, "cell_height_px": 18}));
        assert_eq!(all["theme"], json!({"foreground": "d6deeb", "background": "011627", "palette": ["1=ef5350"], "scheme": "dark"}));
        let older = options(&path, &command, &look, &json!({"shell": {}})).unwrap();
        assert!(older.get("theme").is_none() && older.get("size").is_none());
        let link = parent.join("other");
        symlink(&path, &link).unwrap();
        assert!(options(&link, &command, &look, &known).is_err());
        assert!(options(&path.join("missing"), &command, &look, &known).is_err());
    }

    #[test]
    fn a_reply_cannot_name_a_tab_that_was_there_before() {
        let blocks = vec![BlockInfo { block_id: "b".into(), creator_name: "com.superlogical.terminal".into(), ..Default::default() }];
        let layers = vec![LayerView { blocks, ..Default::default() }];
        let windows = vec![WindowView { window_id: "w".into(), label: "Hours change".into(), layers, ..Default::default() }];
        let view = SessionView { session_id: "s".into(), label: SESSION.into(), windows, ..Default::default() };
        let row = SessionSummary { session_id: "s".into(), label: SESSION.into() };
        assert_eq!(existing(std::slice::from_ref(&row)).unwrap(), Some("s"));
        assert_eq!(label("Hours change", &view), "Hours change 2");
        assert_eq!(label("Notes change", &view), "Notes change");
        assert!(created(&json!({"window_id":"n", "block_ids":["b"]}), &[], Some(&view)).is_err());
        assert!(created(&json!({"window_id":"w", "block_ids":["fresh"]}), &[], Some(&view)).is_err());
        let first = json!({"session_id":"s","initial_windows":[{"window_id":"w", "block_ids":["b"]}]});
        assert!(created(&first, &[row], None).is_err());
        assert_eq!(created(&first, &[], None).unwrap().block_id, "b");
        assert_eq!(created(&json!({"window_id":"n", "block_ids":["fresh"]}), &[], Some(&view)).unwrap().block_id, "fresh");
    }
}
