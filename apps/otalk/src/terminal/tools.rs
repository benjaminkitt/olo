//! A personal app asks to open one named tool, after a native approval.
//! Its Rex process has a separate profile and accepts neither terminal
//! automation nor a destination on this socket.

use super::*;
use std::{io, os::fd::AsRawFd, path::Path};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Tool {
    Hosts,
    AddHost,
    Permissions,
    Account,
    RemoteAccess,
    SshForwarding,
    Sessions,
    Colors,
    Setup,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Hosts => "hosts",
            Self::AddHost => "add-host",
            Self::Account => "account",
            Self::Permissions => "permissions",
            Self::RemoteAccess => "remote-access",
            Self::SshForwarding => "ssh-forwarding",
            Self::Sessions => "sessions",
            Self::Colors => "colors",
            Self::Setup => "setup",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenTool {
    tool: Tool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activation: Option<String>,
}

fn peer(s: &UnixStream) -> Result<()> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: The open socket is borrowed for the call. Read the
    // credentials only after a full successful result.
    let ok = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len) };
    ensure!(ok == 0 && len as usize == size_of::<libc::ucred>() && unsafe { cred.assume_init().uid == libc::geteuid() }, "Open Rex in the same account.");
    Ok(())
}

pub(super) fn personal(root: &Path) -> bool {
    root.file_name().is_some_and(|s| s == "rex-tools") && crate::profile::read(&root.join(".fixture"), 3).is_ok_and(|bytes| bytes == b"rex")
}

fn profile(root: &Path) -> Result<Profile> {
    ensure!(root.is_absolute() && root.file_name().is_some_and(|name| name == "rex-tools"), "Use the app’s private Rex profile.");
    let parent = root.parent().context("Choose an app profile.")?;
    ensure!(parent.canonicalize()? == parent, "Choose an app profile without aliases.");
    crate::profile::private(parent)?;
    if !root.try_exists()? {
        // This reserves the destination atomically and installs only
        // the shipped client. No settings or grants are copied.
        crate::broker::initialize_demo(root, "rex")?;
    }
    let p = Profile::new(Some(root))?;
    ensure!(p.root == root && personal(root), "The app’s private Rex profile isn’t available.");
    let draft = p.registry().read_layers("rex")?;
    ensure!(otalk_examples::matches_demo_base("rex", &draft.base)?, "Open this tool with the installed Rex app.");
    Ok(p)
}

pub fn launch_tool(root: &Path, action: &'static str, activation: Option<String>) -> Result<(), String> {
    let request = serde_json::from_value::<Tool>(action.into()).map_err(|_| "Choose an available Rex tool.".to_owned())?;
    start(root, request, activation, |profile| {
        let args = [std::env::current_exe()?.into_os_string(), "--profile".into(), profile.root.as_os_str().to_owned(), "open".into(), "rex".into(), "--new-window".into()];
        olo_xdg::open::spawn(&args)?;
        Ok(())
    })
    .map_err(|e| e.to_string())
}

fn start(root: &Path, tool: Tool, activation: Option<String>, open: impl FnOnce(&Profile) -> Result<()>) -> Result<()> {
    let p = profile(root)?;
    let path = p.run()?.join("terminal");
    let connect = || match UnixStream::connect(&path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => Ok(None),
        Err(e) => Err(e),
    };
    let server = if let Some(s) = connect()? {
        s
    } else {
        let (send, receive) = mpsc::sync_channel(1);
        let _watch = olo_watch::watch([path.clone()], move |_| {
            let _ = send.try_send(());
        })
        .context("Couldn’t watch for Rex to open.")?;
        if let Some(s) = connect()? {
            s
        } else {
            open(&p)?;
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(s) = connect()? {
                    break s;
                }
                ensure!(Instant::now() < deadline, "Rex didn’t open its tool window.");
                receive.recv_timeout(deadline.saturating_duration_since(Instant::now())).context("Rex didn’t open its tool window.")?;
            }
        }
    };
    peer(&server)?;
    wire::configure(&server)?;
    wire::send(&server, &OpenTool { tool, activation })?;
    wire::receive::<std::result::Result<(), String>>(&server)?.map_err(anyhow::Error::msg)
}

fn request(s: &UnixStream, listener: &UnixListener) -> Result<OpenTool> {
    peer(s)?;
    wire::configure(s)?;
    let packet: OpenTool = wire::receive(s)?;
    if let Some(token) = &packet.activation {
        ensure!(!token.is_empty() && token.len() <= 512 && !token.chars().any(char::is_control), "Invalid window activation.");
    }
    connected(s, listener, None).map_err(anyhow::Error::msg)?;
    Ok(packet)
}

pub(super) fn serve_tools(listener: UnixListener) -> Result<()> {
    std::thread::Builder::new().name("otalk-rex-tools".into()).spawn(move || {
        for peer in listener.incoming() {
            let Ok(socket) = peer else { break };
            let Ok(packet) = request(&socket, &listener) else {
                continue;
            };
            let _ = wire::send(&socket, &otalk_kit::open_rex_tool(packet.tool.name(), packet.activation));
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_and_next_approved_tools_reach_only_the_caller_owned_profile() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).prefix("otalk-tool-host-").tempdir_in("/var/tmp")?;
        let root = dir.path().join("rex-tools");
        assert!(launch_tool(&root, "account:work", None).is_err());
        assert!(!root.exists());
        let mut serving = None;
        start(&root, Tool::Setup, None, |profile| {
            assert_eq!(profile.root, root);
            assert!(personal(&profile.root));
            let listener = UnixListener::bind(profile.run()?.join("terminal"))?;
            serving = Some(std::thread::spawn(move || -> Result<Vec<(Tool, Option<String>)>> {
                let mut seen = Vec::new();
                for _ in 0..2 {
                    let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: The listener stays open and fd is one writable pollfd.
                    ensure!(unsafe { libc::poll(&mut fd, 1, 5000) } == 1, "No tool reached this profile.");
                    let (socket, _) = listener.accept()?;
                    let next = request(&socket, &listener)?;
                    seen.push((next.tool, next.activation));
                    wire::send(&socket, &Ok::<(), String>(()))?;
                }
                Ok(seen)
            }));
            Ok(())
        })?;
        start(&root, Tool::Account, Some("second-click".into()), |_| anyhow::bail!("Rex was already running."))?;
        assert_eq!(serving.unwrap().join().unwrap()?, [(Tool::Setup, None), (Tool::Account, Some("second-click".into()))]);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias)?;
        assert!(start(&alias.join("rex-tools"), Tool::Sessions, None, |_| panic!("A profile alias cannot launch Rex.")).is_err());
        Ok(())
    }

    #[test]
    fn a_personal_rex_request_opens_a_fixed_tool_without_supplying_a_host_or_terminal_input() -> Result<()> {
        let dir = tempfile::Builder::new().prefix("otalk-tools-").tempdir_in("/var/tmp")?;
        let address = dir.path().join("listener");
        let listener = UnixListener::bind(&address)?;
        let accept = |body: Value| -> Result<Tool> {
            let client = UnixStream::connect(&address)?;
            let (server, _) = listener.accept()?;
            wire::send(&client, &body)?;
            Ok(request(&server, &listener)?.tool)
        };
        for tool in [Tool::Hosts, Tool::Account, Tool::Permissions, Tool::AddHost, Tool::RemoteAccess, Tool::SshForwarding, Tool::Sessions, Tool::Colors, Tool::Setup] {
            assert_eq!(accept(serde_json::json!({"tool":tool.name()}))?, tool);
        }
        for body in [
            serde_json::json!({"tool":"account","host":"work"}),
            serde_json::json!({"tool":"sessions","command":"shell"}),
            serde_json::json!({"tool":"colors","profile":"desktop"}),
            serde_json::json!({"tool":"ssh-forwarding","app":"rex"}),
            serde_json::json!({"tool":"ssh-forwarding","host":"work"}),
            serde_json::json!({"tool":"ssh-forwarding","allow":true}),
            serde_json::json!({"tool":"setup","activation":"bad\u{0000}input"}),
            serde_json::json!({"tool":"host.restart"}),
            serde_json::to_value(Request::Inventory)?,
        ] {
            assert!(accept(body).is_err());
        }
        Ok(())
    }
}
