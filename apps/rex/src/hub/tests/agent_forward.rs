//! A host whose control connection outlives its SSH agent channel.
use super::{HostRuntime, RexEndpoint, RexHub, SshSessionPool, mock_control_client};
use russh::server;
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::time::timeout;

struct Host {
    client: russh::keys::PublicKey,
    next: Arc<std::sync::atomic::AtomicUsize>,
    opened: tokio::sync::mpsc::UnboundedSender<russh::ChannelId>,
    forwarded: Option<russh::ChannelId>,
}

impl server::Handler for Host {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, user: &str, key: server::VerifiedPublicKey<'_>) -> Result<server::Auth, Self::Error> {
        Ok(if user == "tester" && key.public_key == &self.client { server::Auth::Accept } else { server::Auth::reject() })
    }

    async fn channel_open_session(&mut self, _: russh::Channel<server::Msg>, reply: server::ChannelOpenHandle, _: &mut server::Session) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn agent_request(&mut self, channel: russh::ChannelId, _: &mut server::Session) -> Result<bool, Self::Error> {
        self.forwarded = Some(channel);
        Ok(true)
    }

    async fn exec_request(&mut self, channel: russh::ChannelId, command: &[u8], session: &mut server::Session) -> Result<(), Self::Error> {
        assert_eq!(self.forwarded.take(), Some(channel));
        assert!(String::from_utf8_lossy(command).contains(olo_rex_client::ssh::AGENT_SOCK_TAG));
        session.channel_success(channel)?;
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        session.data(channel, format!("{}/mock/agent-{n}.sock\n", olo_rex_client::ssh::AGENT_SOCK_TAG))?;
        self.opened.send(channel).unwrap();
        Ok(())
    }
}

// The only request a background attempt may send checks the lock
// without opening the Passwords window. Reject any premature SSH login.
async fn lock_probe(passwords: &UnixListener, ssh: &TcpListener) -> UnixStream {
    let mut socket = tokio::select! {
        biased;
        _ = ssh.accept() => panic!("Rex started a fresh login before Passwords was open"),
        socket = passwords.accept() => socket.unwrap().0,
    };
    let mut line = String::new();
    tokio::io::BufReader::new(&mut socket).read_line(&mut line).await.unwrap();
    assert!(matches!(serde_json::from_str(&line).unwrap(), olo_keychain::Request::Logins { ref url } if url.is_empty()));
    socket
}

async fn answer(mut socket: UnixStream, locked: bool) {
    let response = if locked { olo_keychain::Response::Locked } else { olo_keychain::Response::Logins { logins: vec![] } };
    let mut body = serde_json::to_vec(&response).unwrap();
    body.push(b'\n');
    socket.write_all(&body).await.unwrap();
}

fn unlock(generation: u8) {
    let path = olo_keychain::unlock_path();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, generation.to_string()).unwrap();
    std::fs::rename(tmp, path).unwrap();
}

#[test]
fn the_forwarded_agent_recovers_on_unlock() {
    const CHILD: &str = "OLO_REX_AGENT_FIXTURE";
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        let scratch = crate::test_dir::with_limit("agent-", 107 - "/olo-ssh-agent-wayland-0.sock".len());
        let dir = scratch.path();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "hub::tests::agent_forward::the_forwarded_agent_recovers_on_unlock", "--nocapture"])
            .env_clear()
            .env(CHILD, dir)
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("TMPDIR", dir)
            .env("OLO_KEYCHAIN_SOCKET", dir.join("keys.sock"))
            .current_dir(dir)
            .kill_on_drop(true);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let out = rt.block_on(async { timeout(Duration::from_secs(30), child.output()).await.expect("the private Rex client did not stop").unwrap() });
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{out:?}");
        return;
    };
    assert!(root.is_absolute() && root == std::env::current_dir().unwrap());
    assert_eq!(std::env::var_os("HOME").unwrap(), root.as_os_str());
    assert_eq!(olo_xdg::runtime_dir(), root);
    assert_eq!(olo_keychain::socket_path(), root.join("keys.sock"));
    let folder = root.join(".ssh");
    std::fs::create_dir(&folder).unwrap();
    let changed = Arc::new(tokio::sync::Notify::new());
    let notify = changed.clone();
    let hub = RexHub::test_offline(move |_| notify.notify_one());
    hub.rt.block_on(async {
        let ssh = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let passwords = UnixListener::bind(olo_keychain::socket_path()).unwrap();
        let key = || russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&olo_rex_client::quic::new_token().unwrap()));
        let (host, client) = (key(), key());
        let port = ssh.local_addr().unwrap().port();
        std::fs::write(folder.join("known_hosts"), format!("[127.0.0.1]:{port} {}\n", host.public_key().to_openssh().unwrap())).unwrap();
        std::fs::write(folder.join("id_ed25519"), client.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();
        let mut cfg = server::Config::default();
        cfg.keys.push(host);
        let cfg = Arc::new(cfg);
        let (opened, mut channels) = tokio::sync::mpsc::unbounded_channel();
        let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let login = async || {
            let handler = Host { client: client.public_key().clone(), next: next.clone(), opened: opened.clone(), forwarded: None };
            server::run_stream(cfg.clone(), ssh.accept().await.unwrap().0, handler).await
        };
        let (control, peer) = mock_control_client().await;
        let pool = Arc::new(SshSessionPool::default());
        let mut target = olo_rex_client::SshTarget::parse(&format!("ssh://tester@127.0.0.1:{port}")).unwrap();
        target.config_file = Some("/dev/null".into());
        target.agent_socket = Some(olo_xdg::ssh_agent_socket());
        let mut remote = HostRuntime::test_connected("a", HashMap::new());
        let owner = (remote.host_instance_id, &control);
        remote.control = Some(control.clone());
        remote.endpoint = Some(RexEndpoint::Ssh { target: target.clone(), pool: pool.clone(), askpass: None });
        {
            let mut st = hub.state.lock().unwrap();
            st.hosts.insert("a".into(), remote);
            st.settings.host_policies.entry("a".into()).or_default().allow_ssh_agent = true;
        }
        let socket = || hub.local_shell_opts("a", None).and_then(|opts| opts["env"]["SSH_AUTH_SOCK"].as_str().map(str::to_owned));
        let see = async |want: Option<&str>| {
            while socket().as_deref() != want {
                changed.notified().await;
            }
        };
        hub.inner.give_the_agent_for("a", None, Some(owner));
        answer(lock_probe(&passwords, &ssh).await, false).await;
        let first = login().await.unwrap();
        let channel = channels.recv().await.unwrap();
        see(Some("/mock/agent-1.sock")).await;
        // Only the channel ends. Rex can reuse the live connection
        // without asking for a new login, even while Passwords is locked.
        first.handle().close(channel).await.unwrap();
        answer(lock_probe(&passwords, &ssh).await, true).await;
        channels.recv().await.unwrap();
        see(Some("/mock/agent-2.sock")).await;
        first.handle().disconnect(russh::Disconnect::ConnectionLost, "gone".into(), "en".into()).await.unwrap();
        let _ = first.await;
        answer(lock_probe(&passwords, &ssh).await, true).await;
        see(None).await;

        // A wakeup alone grants nothing. A second unlock races a
        // still-locked answer to the first wakeup.
        unlock(1);
        let stale = timeout(Duration::from_secs(3), lock_probe(&passwords, &ssh)).await.expect("Rex missed the unlock after the SSH connection ended");
        unlock(2);
        answer(stale, true).await;
        let fresh = timeout(Duration::from_secs(3), lock_probe(&passwords, &ssh)).await.expect("Rex missed the unlock during its lock check");
        // The service drops this probe and restarts on a replacement
        // socket. Rex must wait for a reply before starting a fresh login.
        drop(fresh);
        let restarted = UnixListener::bind(root.join("next.sock")).unwrap();
        std::fs::rename(root.join("next.sock"), olo_keychain::socket_path()).unwrap();
        let available = timeout(Duration::from_secs(3), lock_probe(&restarted, &ssh)).await.expect("Rex missed the replacement Passwords socket");
        answer(available, false).await;
        let second = login().await.unwrap();
        channels.recv().await.unwrap();
        see(Some("/mock/agent-3.sock")).await;
        hub.state.lock().unwrap().settings.host_policies.remove("a");
        hub.inner.give_the_agent_for("a", None, Some(owner));
        assert!(socket().is_none());
        assert!(!pool.has_agent(&target));
        second.handle().disconnect(russh::Disconnect::ByApplication, "done".into(), "en".into()).await.unwrap();
        let _ = second.await;
        peer.abort();
    });
}
