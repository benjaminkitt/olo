use super::*;
use olo_keychain::{
    Request, Response, SshKey, SshOrigin, agent,
    app_login::Owner,
    app_ssh::{Query, Reply},
    rex::Proof,
};
use olo_kit::app_access::RememberedAccess;
use olo_protocol::{RexHost, RexSettings};
use russh::{keys, server};
use serde_json::json;
use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener, UnixStream},
    time::timeout,
};

/// A process chooses its terminal profile and its Passwords once, so each
/// test has a program of its own. False in the one that started it.
fn in_its_own_program(home: &Path, setup: impl FnOnce(&mut std::process::Command)) -> bool {
    olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
        cmd.env_clear().env("OLO_HEADLESS", "1").env("OLO_KEYCHAIN_SOCKET", home.join("keys.sock"));
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(key, home);
        }
        setup(cmd);
    })
    .is_none()
}

/// A host's SSH server. The path it gives for the agent says whose script
/// Rex ran there: its own, or one for an OTalk app.
struct Host;

impl server::Handler for Host {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _: &str, _: server::VerifiedPublicKey<'_>) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }

    async fn channel_open_session(&mut self, _: russh::Channel<server::Msg>, reply: server::ChannelOpenHandle, _: &mut server::Session) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn agent_request(&mut self, _: russh::ChannelId, _: &mut server::Session) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn exec_request(&mut self, channel: russh::ChannelId, command: &[u8], session: &mut server::Session) -> Result<(), Self::Error> {
        let path = if String::from_utf8_lossy(command).contains("olo-otalk-") { "/mock/app.sock" } else { "/mock/rex.sock" };
        session.channel_success(channel)?;
        session.data(channel, format!("{}{path}\n", olo_rex_client::ssh::AGENT_SOCK_TAG))
    }
}

/// A program on the host asks the agent for its keys. None if Rex turns
/// the program away.
async fn keys_there(host: &server::Handle) -> Option<Vec<String>> {
    let listing = async {
        let mut stream = host.channel_open_agent().await.ok()?.into_stream();
        stream.write_all(&agent::framed(Some(vec![agent::REQUEST_IDENTITIES]))).await.ok()?;
        let mut answer = vec![0; stream.read_u32().await.ok()? as usize];
        stream.read_exact(&mut answer).await.ok()?;
        // (The answer's kind and the number of keys come first.)
        let (mut at, mut names) = (5, Vec::new());
        while at < answer.len() {
            agent::take(&answer, &mut at)?;
            names.push(String::from_utf8_lossy(agent::take(&answer, &mut at)?).into_owned());
        }
        Some(names)
    };
    timeout(Duration::from_secs(10), listing).await.expect("the agent never answered")
}

/// The next request that reaches Passwords.
async fn asked(passwords: &UnixListener) -> (Request, UnixStream) {
    let mut socket = timeout(Duration::from_secs(10), passwords.accept()).await.expect("Passwords was asked nothing").unwrap().0;
    let mut line = String::new();
    BufReader::new(&mut socket).read_line(&mut line).await.unwrap();
    (serde_json::from_str(&line).unwrap(), socket)
}

async fn reply(mut socket: UnixStream, response: Response) {
    let mut body = serde_json::to_vec(&response).unwrap();
    body.push(b'\n');
    socket.write_all(&body).await.unwrap();
}

fn key(name: &str) -> SshKey {
    SshKey { key: "AAAA".into(), comment: name.into() }
}

/// The Rex app that Olo ships runs without the standalone client, on a
/// host with “Sign in to other hosts with your SSH keys” turned on. The
/// permission is enough, and Passwords is asked as the standalone client
/// asks it. An earlier release needed Request Access as well. The person
/// chose Always Allow there, and that still means no question until they
/// revoke it.
#[test]
fn the_shipped_app_follows_the_host_permission() {
    let scratch = crate::test_dir::with_limit("shipped-", 90);
    if !in_its_own_program(scratch.path(), |_| {}) {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let folder = olo_xdg::data_dir().join("otalk/rex");
    let _client = crate::HostedRex::prepare(&folder.join("terminal")).unwrap();
    let (installed, locked) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
    let (still_installed, still_locked, consented) = (installed.clone(), locked.clone(), AtomicBool::new(false));
    let access = RememberedAccess::open(&folder, "art", "rex", "olo").while_current(move || still_installed.load(Ordering::Acquire));
    app_ssh::test_install(access.clone(), move |query| {
        Some(match query {
            Query::Authorize { .. } if !consented.swap(true, Ordering::AcqRel) => Response::AppSsh { reply: Reply::Granted { proof: Proof("synthetic".into()), remember: true } },
            Query::Check { .. } => Response::AppSsh { reply: Reply::Valid },
            Query::Keys { .. } if still_locked.load(Ordering::Acquire) => Response::Locked,
            Query::Keys { .. } => Response::SshKeys { keys: vec![key("always allowed")] },
            _ => panic!("the host permission is enough: {query:?}"),
        })
    });
    let changes = Arc::new(tokio::sync::Notify::new());
    let signal = changes.clone();
    let hub = RexHub::test_offline(move |event| {
        if matches!(event, HubNotice::StateChanged) {
            signal.notify_one();
        }
    });
    hub.rt.block_on(async {
        let (ssh, passwords) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), UnixListener::bind(olo_keychain::socket_path()).unwrap());
        let port = ssh.local_addr().unwrap().port();
        let secret = || keys::PrivateKey::from(keys::ssh_key::private::Ed25519Keypair::from_seed(&olo_rex_client::quic::new_token().unwrap()));
        let (host, login) = (secret(), secret());
        let public = host.public_key().to_openssh().unwrap();
        std::fs::create_dir(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/known_hosts"), format!("[127.0.0.1]:{port} {public}\n")).unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), login.to_openssh(keys::ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();
        let mut config = server::Config::default();
        config.keys.push(host);

        let address = format!("tester@127.0.0.1:{port}");
        let mut target = olo_rex_client::SshTarget::parse(&format!("ssh://{address}")).unwrap();
        target.config_file = Some("/dev/null".into());
        target.agent_socket = Some(home.join("no-agent.sock"));
        let pool = Arc::new(olo_rex_client::SshSessionPool::default());
        let mut record = RexHost { id: "build".into(), endpoint: format!("ssh://{address}"), ..Default::default() };
        record.grants.ssh_keys = true;
        let mut desktop = RexSettings { hosts: vec![record], ..Default::default() };
        crate::shared::apply(&desktop, &mut hub.state.lock().unwrap().settings);
        let (control, _requests) = hub.test_requests().await;
        let mut h = HostRuntime::test_connected("build", Default::default());
        h.label = "Build box".into();
        h.control = Some(control);
        h.endpoint = Some(RexEndpoint::Ssh { target: target.clone(), pool: pool.clone(), askpass: None });
        let proved = public.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
        h.verified_ssh = Some(Verified { user: "tester".into(), hostname: "127.0.0.1".into(), port, key: proved.clone() });
        hub.state.lock().unwrap().hosts.insert("build".into(), h);

        // What the page says, and where a new terminal there finds the agent.
        let reach = async |state: State, path: Option<&str>| {
            let arrived = async {
                loop {
                    let given = hub.local_shell_opts("build", None).and_then(|opts| opts["env"]["SSH_AUTH_SOCK"].as_str().map(str::to_owned));
                    if matches!(hub.forwarding("build"), Status::Ready { state: now, .. } if now == state) && given.as_deref() == path {
                        return;
                    }
                    changes.notified().await;
                }
            };
            timeout(Duration::from_secs(10), arrived).await.expect("the host never got there");
        };
        let press = async || {
            let Status::Ready { selection, .. } = hub.forwarding("build") else { panic!("the page has nothing to press") };
            let (tx, rx) = tokio::sync::oneshot::channel();
            hub.change_forwarding(selection, move |done| drop(tx.send(done)));
            rx.await.unwrap().unwrap();
        };

        // The app as an earlier release left it, with Always Allow chosen.
        press().await;
        let (stream, _) = timeout(Duration::from_secs(10), ssh.accept()).await.expect("Rex never signed in").unwrap();
        let session = server::run_stream(Arc::new(config), stream, Host).await.unwrap();
        let there = session.handle();
        reach(State::Remembered, Some("/mock/app.sock")).await;

        // This release. The choice stands, and waits for a locked Passwords.
        hub.inner.observe_forwarding();
        reach(State::Allowed, Some("/mock/rex.sock")).await;
        locked.store(true, Ordering::Release);
        let unlock = async {
            let (request, socket) = asked(&passwords).await;
            assert!(matches!(request, Request::Unlock), "{request:?}");
            locked.store(false, Ordering::Release);
            reply(socket, Response::Unlocked).await;
        };
        let (names, ()) = tokio::join!(keys_there(&there), unlock);
        assert_eq!(names.unwrap(), ["always allowed"]);

        // Revoked in Review Access, the host is asked about like any other,
        // by its address and the key it proved.
        let (permission, _) = access.list().pop().unwrap();
        access.revoke(&permission).unwrap();
        let origin = SshOrigin { host: "Build box".into(), address, terminal: None, key: Some(proved) };
        let question = async || {
            let (request, socket) = asked(&passwords).await;
            assert!(matches!(&request, Request::SshKeysFor { origin: from } if *from == origin), "{request:?}");
            reply(socket, Response::SshKeys { keys: vec![key("laptop"), key("work")] }).await;
        };
        let (names, ()) = tokio::join!(keys_there(&there), question());
        assert_eq!(names.unwrap(), ["laptop", "work"]);
        assert_eq!(hub.state.lock().unwrap().hosts["build"].agent_keys, Some(Ok(vec!["laptop".into(), "work".into()])));

        // Stop lasts as long as the connection, or until Start.
        press().await;
        reach(State::Stopped, None).await;
        assert!(keys_there(&there).await.is_none());
        press().await;
        reach(State::Allowed, Some("/mock/rex.sock")).await;
        press().await;
        reach(State::Stopped, None).await;
        let (next, _later) = hub.test_requests().await;
        let instance = crate::screens_sock::next_host_instance_id();
        {
            let mut st = hub.state.lock().unwrap();
            let h = st.hosts.get_mut("build").unwrap();
            (h.host_instance_id, h.control) = (instance, Some(next.clone()));
            st.reconcile_forwarding("build");
        }
        hub.inner.give_the_agent_for("build", None, Some((instance, &next)));
        reach(State::Allowed, Some("/mock/rex.sock")).await;

        // Without the host permission there is nothing to ask about.
        desktop.hosts[0].grants.ssh_keys = false;
        hub.follow_shared(&desktop);
        assert!(matches!(hub.forwarding("build"), Status::NeedsPermission { .. }) && keys_there(&there).await.is_none());
        desktop.hosts[0].grants.ssh_keys = true;
        hub.follow_shared(&desktop);
        reach(State::Allowed, Some("/mock/rex.sock")).await;
        let (names, ()) = tokio::join!(keys_there(&there), question());
        assert_eq!(names.unwrap(), ["laptop", "work"]);

        // Every OTalk app runs one program. Rex says which app wants the
        // item it pastes, so that an approval for it covers no other.
        let pasting = tokio::task::spawn_blocking(|| crate::bridge::fetch_op_reference("op://Personal/Rex/password", ""));
        let (request, socket) = asked(&passwords).await;
        let rex = Owner { installation: access.installation().unwrap(), epoch: 0, app_id: "rex".into(), app: "Rex".into() };
        assert!(matches!(&request, Request::Reference { app: Some(app), .. } if *app == rex), "{request:?}");
        reply(socket, Response::Secrets { values: vec!["synthetic".into()] }).await;
        assert_eq!(pasting.await.unwrap().as_deref(), Ok("synthetic"));

        // The app is removed while it runs.
        installed.store(false, Ordering::Release);
        assert!(!access.refresh());
        let withdrawn = async {
            while pool.has_agent(&target) {
                changes.notified().await;
            }
        };
        timeout(Duration::from_secs(10), withdrawn).await.expect("a removed app still offers the keys");
        assert!(keys_there(&there).await.is_none());
    });
}

/// A process can run on for hours after the app quits, while the clipboard
/// has what it copied. Only one process at a time speaks for hosts, so the
/// person who starts Rex again would have no keys there until then.
#[test]
fn an_app_that_quits_stops_speaking_for_hosts() {
    let scratch = crate::test_dir::with_limit("quits-", 90);
    if !in_its_own_program(scratch.path(), |_| {}) {
        return;
    }
    let folder = olo_xdg::data_dir().join("otalk/rex");
    let _client = crate::HostedRex::prepare(&folder.join("terminal")).unwrap();
    app_ssh::test_install(RememberedAccess::open(&folder, "art", "rex", "olo"), |query| panic!("no host is connected: {query:?}"));
    let ended = olo_kit::lint::program_that_ends(|_| {});
    let (tx, claimed) = mpsc::channel();
    app_ssh::claim(move || tx.send(app_ssh::shipped()).unwrap());
    assert!(claimed.recv_timeout(Duration::from_secs(10)).expect("the shipped app was refused"));
    olo_kit::quit();
    ended.recv_timeout(Duration::from_secs(10)).expect("the app never quit");
    assert!(!app_ssh::shipped());
}

/// Passwords keeps one `op` approval per host, so Rex says which host a
/// command came from. It goes by what this client verified about the
/// connection that the request came in on. With nothing verified it names
/// the connection, and an approval ends with that.
#[test]
fn an_op_names_the_host_that_its_own_connection_proved() {
    let scratch = crate::test_dir::new("op-host-");
    if !in_its_own_program(scratch.path(), |cmd| {
        // Demo mode answers for the host's agents service, which isn't there.
        cmd.env("OLO_REX_DEMO", "1").env("OLO_REX_BRIDGE_BIN", scratch.path());
    }) {
        return;
    }
    assert!(crate::server::demo_mode());
    let op = PathBuf::from(std::env::var_os("OLO_REX_BRIDGE_BIN").unwrap()).join("olo-op");
    std::fs::write(&op, "#!/bin/sh\nprintf %s \"$OLO_REX_OP_HOST\"\n").unwrap();
    std::fs::set_permissions(&op, Permissions::from_mode(0o700)).unwrap();
    let hub = RexHub::test_offline(|_| {});
    let (current, _requests) = hub.rt.block_on(hub.test_requests());
    let (earlier, _others) = hub.rt.block_on(hub.test_requests());
    for id in ["build", "staging", "here", "socket"] {
        let mut h = HostRuntime::test_connected(id, Default::default());
        h.control = Some(current.clone());
        match id {
            "here" => (h.is_local, h.endpoint_raw) = (true, "local".into()),
            "socket" => (h.is_local, h.endpoint_raw) = (true, "unix:///srv/rex.sock".into()),
            _ => {}
        }
        let mut st = hub.state.lock().unwrap();
        st.settings.host_policies.insert(id.into(), crate::settings::HostBridgePolicy { allow_passwords_op: true, ..Default::default() });
        st.hosts.insert(id.into(), h);
    }
    let asks = |host: &str, from: &ControlClient| {
        // A host can put what it likes in a request.
        let request = json!({ "args": ["read", "op://Work/Deploy/password"], "origin": { "host": "local" }, "host": "local" });
        let answer = hub.rt.block_on(hub.inner.handle_client_perform(host, Some(from), "olo.op".into(), Some(request), None, None, None, None)).unwrap();
        assert!(answer["ok"] == true, "{answer}");
        serde_json::from_str::<OpOrigin>(answer["stdout"].as_str().unwrap()).unwrap().host
    };
    let verify = |host: &str, key: &str| {
        let peer = Verified { user: "deploy".into(), hostname: "build.example".into(), port: 22, key: key.into() };
        hub.state.lock().unwrap().hosts.get_mut(host).unwrap().verified_ssh = Some(peer);
    };
    let connection = |control: &ControlClient| Some(OpHost::Connection { id: control.connection_id() });
    assert_ne!(connection(&current), connection(&earlier));
    assert_eq!(asks("build", &current), connection(&current), "no key was verified");
    verify("build", "ssh-ed25519 AAAA");
    verify("staging", "ssh-ed25519 AAAA");
    let build = OpHost::Ssh { id: "build".into(), user: "deploy".into(), hostname: "build.example".into(), port: 22, key: *blake3::hash(b"ssh-ed25519 AAAA").as_bytes() };
    assert_eq!(asks("build", &current), Some(build.clone()));
    assert!(asks("staging", &current).is_some_and(|host| host != build), "another host of the same client");
    assert_eq!(asks("build", &earlier), None, "a connection that another one replaced");
    verify("build", "ssh-ed25519 BBBB");
    assert!(asks("build", &current).is_some_and(|host| host != build), "another machine at the same name");
    assert_eq!(asks("here", &current), Some(OpHost::Local));
    assert_eq!(asks("socket", &current), connection(&current), "a socket can lead to another computer");
    hub.state.lock().unwrap().hosts.get_mut("socket").unwrap().control = Some(earlier.clone());
    assert_eq!(asks("socket", &earlier), connection(&earlier), "each connection to a socket is its own");
    assert_eq!(asks("socket", &current), None, "a connection that another one replaced");
}

#[test]
fn hosted_forwarding_requires_both_grants_and_tracks_the_verified_account() {
    let home = crate::test_dir::new("rex-permit-");
    if !in_its_own_program(home.path(), |_| {}) {
        return;
    }
    // The shipped app's folder is there too. This app runs in another one,
    // so the host permission alone is never enough for it.
    std::fs::create_dir_all(olo_xdg::data_dir().join("otalk/rex")).unwrap();
    let _client = crate::HostedRex::prepare(&home.path().join("terminal")).unwrap();
    let access = RememberedAccess::open(home.path(), "art", "rex", "olo");
    let choices = Mutex::new(vec![false, true]);
    let issued = Mutex::new(None);
    app_ssh::test_install(access.clone(), move |query| match query {
        Query::Authorize { connection, .. } => {
            *issued.lock().unwrap() = Some(connection);
            let remember = choices.lock().unwrap().pop().expect("an unexpected question");
            Some(Response::AppSsh { reply: Reply::Granted { proof: Proof("synthetic".into()), remember } })
        }
        Query::Check { ticket } if issued.lock().unwrap().take_if(|id| *id == ticket.connection).is_some() => Some(Response::AppSsh { reply: Reply::Valid }),
        // No background check succeeds. No SSH transport can start.
        Query::Check { .. } => Some(Response::Locked),
        _ => panic!("no remote program is connected"),
    });

    let changes = Arc::new(tokio::sync::Notify::new());
    let signal = changes.clone();
    let hub = RexHub::test_offline(move |event| {
        if matches!(event, HubNotice::StateChanged) {
            signal.notify_one();
        }
    });
    let mut desktop = RexSettings::default();
    let address = "ssh://alice@127.0.0.1:1";
    let mut target = olo_rex_client::SshTarget::parse(address).unwrap();
    target.config_file = Some("/dev/null".into());
    target.agent_socket = Some(home.path().join("login.sock"));
    let pool = Arc::new(olo_rex_client::SshSessionPool::default());
    let (ctrl, _requests) = hub.rt.block_on(hub.test_requests());
    for id in ["build", "alias"] {
        let mut record = RexHost { id: id.into(), endpoint: address.into(), ..Default::default() };
        record.grants.ssh_keys = true;
        desktop.hosts.push(record);
        let mut h = HostRuntime::test_connected(id, Default::default());
        h.control = Some(ctrl.clone());
        h.endpoint = Some(RexEndpoint::Ssh { target: target.clone(), pool: pool.clone(), askpass: None });
        h.verified_ssh = Some(Verified { user: "alice".into(), hostname: "build.example".into(), port: 22, key: "ssh-ed25519 synthetic".into() });
        hub.state.lock().unwrap().hosts.insert(id.into(), h);
    }
    crate::shared::apply(&desktop, &mut hub.state.lock().unwrap().settings);
    let shown = |key, want| {
        let Status::Ready { account, state, selection, offered } = hub.forwarding(key) else { panic!("missing SSH account") };
        assert!(account.contains("alice@build.example") && state == want && !offered);
        selection
    };
    let change = |selection| {
        let (tx, rx) = mpsc::channel();
        hub.change_forwarding(selection, move |answer| tx.send(answer).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).expect("forwarding request timed out")
    };
    change(shown("build", State::Off)).unwrap();
    let old = shown("build", State::Remembered);
    shown("alias", State::Off);
    let (permission, label) = access.list().pop().unwrap();
    let toggle = |desktop: &mut RexSettings| {
        desktop.hosts[0].grants.ssh_keys = false;
        hub.follow_shared(desktop);
        assert!(matches!(hub.forwarding("build"), Status::NeedsPermission { .. }));
        desktop.hosts[0].grants.ssh_keys = true;
        hub.follow_shared(desktop);
    };
    toggle(&mut desktop);
    assert!(change(old).is_err());
    change(shown("build", State::Remembered)).unwrap();
    assert!(access.list().is_empty());
    change(shown("build", State::Off)).unwrap();
    shown("build", State::Once);
    toggle(&mut desktop);
    shown("build", State::Off);

    // Subscribe now so no earlier access job can apply the receipt from
    // the other window. The offline hub runs these jobs on this thread.
    hub.inner.observe_forwarding();
    let expect = |want| {
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    changes.notified().await;
                    if matches!(hub.forwarding("build"), Status::Ready { state, .. } if state == want) {
                        break;
                    }
                }
            })
            .await
            .expect("missing access notification");
        });
    };
    access.remember_with_receipt_at(&permission, &label, access.epoch(&permission), "synthetic").unwrap();
    expect(State::Remembered);
    access.revoke(&permission).unwrap();
    expect(State::Off);
    assert!(!pool.has_agent(&target));
}
