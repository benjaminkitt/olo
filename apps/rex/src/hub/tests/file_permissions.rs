//! What a host may do with files here, and what stops as the person takes
//! a permission back.
use super::*;
use crate::forwards::Made;
use olo_protocol::{RexForwardMaker, RexHost, RexKept, RexKeptForward, RexSettings, RexSyncDirection};
use olo_rex_sync::wire::{FolderSource, Options, receive, send};
use russh::server;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use tokio::net::{TcpListener, UnixStream};

/// A hub in a program of its own, with a home that is the test's. None in
/// the program that started it, once the test has passed there.
fn private_hub() -> Option<Arc<RexHub>> {
    let mut scratch = None;
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let dir = scratch.insert(crate::test_dir::new("rex-files-")).path();
        child.env_clear().env("OLO_HEADLESS", "1").env("OLO_REX_DEMO", "1").current_dir(dir);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            child.env(name, dir);
        }
    })
    .is_some()
    {
        return None;
    }
    // Demo mode answers for the host's agents service, which isn't there.
    assert!(crate::server::demo_mode());
    Some(RexHub::test_offline(|_| {}))
}

/// The desktop's settings with one host in them, which may do nothing yet.
fn with_studio() -> RexSettings {
    RexSettings { hosts: vec![RexHost { id: "Studio".into(), endpoint: "ssh://you@studio.example".into(), ..Default::default() }], ..Default::default() }
}

/// Puts that host in the hub, connected, and reached over SSH at `at`.
fn reach_studio(hub: &RexHub, at: SocketAddr) {
    let mut target = olo_rex_client::SshTarget::parse(&format!("ssh://you@{at}")).unwrap();
    target.config_file = Some("/dev/null".into());
    target.agent_socket = Some(olo_xdg::home_dir().unwrap().join("no-agent.sock"));
    let mut host = HostRuntime::test_connected("Studio", HashMap::new());
    host.endpoint = Some(RexEndpoint::Ssh { target, pool: Arc::new(SshSessionPool::default()), askpass: None });
    hub.state.lock().unwrap().hosts.insert("Studio".into(), host);
}

/// Whether the helper of this Olo is on the host yet.
static HELPER_THERE: AtomicBool = AtomicBool::new(true);

/// The process that watches a folder on the host.
static WATCHER: AtomicI32 = AtomicI32::new(0);

/// The host's SSH server. Its helper takes in what it is sent, into `there`,
/// and can do nothing else. With a `home` it is the helper Rex carries.
struct Studio {
    there: PathBuf,
    home: Option<PathBuf>,
    channels: HashMap<russh::ChannelId, russh::Channel<server::Msg>>,
}

impl server::Handler for Studio {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _: &str, _: server::VerifiedPublicKey<'_>) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }

    async fn channel_open_session(&mut self, channel: russh::Channel<server::Msg>, reply: server::ChannelOpenHandle, _: &mut server::Session) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(&mut self, channel: russh::ChannelId, command: &[u8], session: &mut server::Session) -> Result<(), Self::Error> {
        if let Some(home) = &self.home {
            let mut program = tokio::process::Command::new("/bin/sh");
            let command = String::from_utf8_lossy(command);
            program.arg("-c").arg(format!("exec {command}")).env("HOME", home).env("PATH", "/usr/bin:/bin").kill_on_drop(true);
            let mut program = program.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
            if command.contains(" sync watch ") {
                WATCHER.store(program.id().unwrap() as i32, Ordering::SeqCst);
            }
            let (mut input, mut output) = (program.stdin.take().unwrap(), program.stdout.take().unwrap());
            session.channel_success(channel)?;
            let (mut sent, mut answer) = tokio::io::split(self.channels.remove(&channel).unwrap().into_stream());
            let client = session.handle();
            tokio::spawn(async move { tokio::io::copy(&mut sent, &mut input).await });
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut output, &mut answer).await;
                let _ = client.eof(channel).await;
                let status = program.wait().await.unwrap().code().unwrap_or(1);
                let _ = client.exit_status_request(channel, status as u32).await;
                client.close(channel).await
            });
            return Ok(());
        }
        assert!(String::from_utf8_lossy(command).contains(" sync receive "), "{}", String::from_utf8_lossy(command));
        session.channel_success(channel)?;
        if !HELPER_THERE.load(Ordering::SeqCst) {
            session.exit_status_request(channel, 127)?;
            return session.close(channel);
        }
        let mut channel = self.channels.remove(&channel).unwrap().into_stream();
        let (helper, far) = std::os::unix::net::UnixStream::pair().unwrap();
        far.set_nonblocking(true).unwrap();
        let (mut far, there) = (UnixStream::from_std(far).unwrap(), self.there.clone());
        std::thread::spawn(move || receive(helper, &there, Options::default()));
        tokio::spawn(async move { tokio::io::copy_bidirectional(&mut channel, &mut far).await });
        Ok(())
    }
}

/// Starts that server, and returns the folder it takes files into.
fn start_studio(hub: &RexHub) -> PathBuf {
    start_studio_in(hub, None)
}

fn start_studio_in(hub: &RexHub, on_host: Option<PathBuf>) -> PathBuf {
    let home = olo_xdg::home_dir().unwrap();
    let key = || russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&olo_rex_client::quic::new_token().unwrap()));
    let (host, person) = (key(), key());
    let listener = hub.rt.block_on(TcpListener::bind(("127.0.0.1", 0))).unwrap();
    let at = listener.local_addr().unwrap();
    std::fs::create_dir(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/known_hosts"), format!("[127.0.0.1]:{} {}\n", at.port(), host.public_key().to_openssh().unwrap())).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), person.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();
    let mut config = server::Config::default();
    config.keys.push(host);
    let (config, there) = (Arc::new(config), home.join("there"));
    let into = there.clone();
    hub.rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let session = server::run_stream(config.clone(), stream, Studio { there: into.clone(), home: on_host.clone(), channels: HashMap::new() }).await.unwrap();
            tokio::spawn(session);
        }
    });
    reach_studio(hub, at);
    there
}

/// That server with the helper Rex carries, and a folder of its kept both
/// ways. Returns the folder there.
fn start_studio_with_a_folder(hub: &RexHub, helper: HostHelper) -> PathBuf {
    let home = olo_xdg::home_dir().unwrap().join("host");
    let (helpers, there) = (home.join(".local/share/olo/rex-link"), home.join("seeds"));
    std::fs::create_dir_all(&helpers).unwrap();
    std::fs::create_dir(&there).unwrap();
    let build = crate::link::BUILDS.iter().find(|build| build.machines.contains(&std::env::consts::ARCH)).unwrap();
    let file = helpers.join(format!("olo-rex-link-{}-{}", crate::link::ID, std::env::consts::ARCH));
    std::fs::write(&file, build.bytes).unwrap();
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    start_studio_in(hub, Some(home));
    hub.state.lock().unwrap().hosts.get_mut("Studio").unwrap().helper = helper;
    let mut rex = with_studio();
    rex.hosts[0].grants.save_files = true;
    rex.kept.push(RexKept { host: "Studio".into(), there: there.to_str().unwrap().into(), direction: RexSyncDirection::Both, ..Default::default() });
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    hub.follow_shared(&rex);
    there
}

fn soon<T>(hub: &RexHub, late: &str, work: impl Future<Output = T>) -> T {
    hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), work).await.unwrap_or_else(|_| panic!("{late}")) })
}

fn until(hub: &RexHub, late: &str, done: impl Fn() -> bool) {
    soon(hub, late, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
}

fn ask(hub: &RexHub, host: &str, action: &str, args: Value) -> Value {
    let asked = hub.inner.handle_client_perform(host, None, action.to_owned(), Some(json!({ "args": args })), None, None, None, None);
    soon(hub, "no answer in time", asked).unwrap_or_else(|| panic!("{action} had no answer"))
}

fn refused(answer: &Value) -> bool {
    answer["ok"] == false && answer["data"]["code"] == bridge::REFUSED
}

#[test]
fn leave_to_send_files_is_no_leave_to_read_them() {
    let Some(hub) = private_hub() else { return };
    let home = olo_xdg::home_dir().unwrap();
    let (notes, text) = (home.join("notes.txt"), "for this computer alone");
    std::fs::write(&notes, text).unwrap();
    // The last two are as a release before the switches were apart wrote them.
    let rex: RexSettings = serde_json::from_value(json!({ "hosts": [
        { "id": "sends", "endpoint": "ssh://you@sends.example", "grants": { "save_files": true } },
        { "id": "reads", "endpoint": "ssh://you@reads.example", "grants": { "read_files": true } },
        { "id": "had it on", "endpoint": "ssh://you@on.example", "grants": { "send_files": true } },
        { "id": "had it off", "endpoint": "ssh://you@off.example", "grants": { "open_links": true, "send_files": false } },
    ] }))
    .unwrap();
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    for (host, sends, reads) in [("sends", true, false), ("reads", false, true), ("had it on", true, true), ("had it off", false, false), ("unknown", false, false)] {
        let (get, ls) = (ask(&hub, host, "olo.get", json!([notes])), ask(&hub, host, "olo.ls", json!([home])));
        if reads {
            assert!(get["ok"] == true && get["files"][0]["size"] == text.len(), "{host}: {get}");
            assert!(ls["ok"] == true && ls["stdout"].as_str().unwrap().contains("notes.txt"), "{host}: {ls}");
        } else {
            for answer in [get, ls] {
                assert!(refused(&answer) && answer["stderr"].as_str().unwrap().contains("Read any file on this computer"), "{host}: {answer}");
                assert!(answer["files"].is_null() && answer["stdout"].is_null(), "{host}: {answer}");
            }
        }
        // (One that may send gets as far as the host, which isn't connected.)
        let send = ask(&hub, host, "olo.send", json!(["/srv/report.txt"]));
        assert_eq!(refused(&send), !sends, "{host}: {send}");
    }
}

/// `olo send` and `olo sync` put a host's folder in the host's own folder in
/// Downloads, under its last name. “..” isn't one. The host can put a link
/// where the folder was after Rex looked there, and the engine refuses it.
#[test]
fn a_hosts_folder_never_leads_out_of_its_own() {
    let Some(hub) = private_hub() else { return };
    {
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert("Studio".into(), HostRuntime::test_connected("Studio", HashMap::new()));
        state.settings.host_policies.insert("Studio".into(), crate::settings::HostBridgePolicy { allow_send_files: true, ..Default::default() });
    }
    for (action, args) in
        [("olo.send", json!(["/srv/.."])), ("olo.send", json!(["/srv/notes", "/srv/../", "--mirror"])), ("olo.sync", json!(["/srv/..", "--to-host"])), ("olo.sync", json!(["/srv/../", "--two-way"]))]
    {
        let answer = ask(&hub, "Studio", action, args);
        assert!(answer["ok"] == false && answer["stderr"].as_str().unwrap().contains("/srv/.."), "{action}: {answer}");
    }
    assert!(hub.state.lock().unwrap().kept.is_empty());

    let home = olo_xdg::home_dir().unwrap();
    let here = kept_here("Studio", "/srv/notes").unwrap();
    let (private, there) = (home.join("private"), home.join("there"));
    for (folder, file) in [(&private, "key"), (&there, "planted")] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join(file), file).unwrap();
    }
    std::fs::create_dir_all(here.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&private, &here).unwrap();
    let sync = |from: &Path, to: &Path| {
        let (near, far) = std::os::unix::net::UnixStream::pair().unwrap();
        let source = FolderSource::new(from);
        let sending = std::thread::spawn(move || send(near, &source, Options::default()).is_ok());
        let received = receive(far, to, Options::default()).is_ok();
        (sending.join().unwrap(), received)
    };
    assert_eq!(sync(&here, &there), (false, false));
    assert!(!there.join("key").exists(), "a folder outside the host's own was sent to it");
    assert_eq!(sync(&there, &here), (false, false));
    assert!(!private.join("planted").exists(), "the host wrote outside its own folder");
}

/// There can be a link where a host's folder in Downloads goes. The host may
/// have sent it, or the person made it. What it leads to is sent to the host
/// only while the host may read any file here, and nothing is saved there.
#[test]
fn a_link_is_followed_only_to_read_and_with_leave() {
    let Some(hub) = private_hub() else { return };
    let there = start_studio(&hub);
    let (own, private) = (host_here("Studio").unwrap(), olo_xdg::home_dir().unwrap().join("private"));
    std::fs::create_dir_all(private.join("notes")).unwrap();
    std::fs::write(private.join("notes/key"), "key").unwrap();
    let mut rex = with_studio();
    rex.hosts[0].grants.save_files = true;
    rex.kept.push(RexKept { host: "Studio".into(), there: "/srv/notes".into(), ..Default::default() });
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    let sync = || ask(&hub, "Studio", "olo.sync", json!(["wait", "/srv/notes"]));
    let row = || match &hub.state.lock().unwrap().kept[0].state {
        KeptState::Failed(why) => why.clone(),
        other => format!("{other:?}"),
    };
    let (unread, unsaved) = ("is a link. Rex follows it only while “Read any file on this computer” is on", "is a link, so Rex doesn’t save files there");

    for (link, leads_to) in [(own.clone(), private.clone()), (own.join("notes"), private.join("notes"))] {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(leads_to, &link).unwrap();
        for (direction, reads, why) in [(RexSyncDirection::ToHost, false, unread), (RexSyncDirection::FromHost, true, unsaved), (RexSyncDirection::Both, true, unsaved)] {
            rex.kept[0].direction = direction;
            rex.hosts[0].grants.read_files = reads;
            hub.follow_shared(&rex);
            let answer = sync();
            assert!(refused(&answer) && answer["stderr"].as_str().unwrap().contains(why), "{link:?} {direction:?}: {answer}");
            assert!(row().contains(why), "{link:?} {direction:?}: {}", row());
        }
        assert!(!there.join("key").exists(), "{link:?}: what it leads to was sent without leave");

        rex.kept[0].direction = RexSyncDirection::ToHost;
        hub.follow_shared(&rex);
        let answer = sync();
        assert!(answer["ok"] == true && there.join("key").exists(), "{link:?}: {answer}");
        rex.hosts[0].grants.read_files = false;
        hub.follow_shared(&rex);
        until(&hub, "a folder behind a link was kept without leave", || row().contains(unread));
        std::fs::remove_dir_all(&there).unwrap();
        if link == own {
            let answer = ask(&hub, "Studio", "olo.send", json!(["/srv/notes"]));
            assert!(refused(&answer) && answer["stderr"].as_str().unwrap().contains(unsaved), "{answer}");
        }
        std::fs::remove_file(&link).unwrap();
    }

    // With a folder in the link's place, Try Again takes it up again. The
    // window calls this from its own thread, where it once ended Rex.
    std::fs::create_dir(own.join("notes")).unwrap();
    hub.retry_kept("Studio", "/srv/notes");
    until(&hub, "Try Again did nothing", || !row().contains(unread));
    let answer = sync();
    assert!(answer["ok"] == true, "{answer}");
    if crate::link::syncs() {
        std::fs::write(own.join("notes/later"), "later").unwrap();
        until(&hub, "the folder wasn't kept again", || there.join("later").exists());
    }
}

/// A host is connected before its helper is known to be there. After an
/// upgrade it has an older one, which the connection uses at first. Its
/// folders then stood still until Rex was started again.
#[test]
fn a_kept_folder_starts_as_its_hosts_helper_comes() {
    let Some(hub) = private_hub() else { return };
    if !crate::link::syncs() {
        eprintln!("not tried: this build's helper can't keep folders in step. Install zig and rebuild olo-rex with OLO_REX_LINK_SKIP unset.");
        return;
    }
    let there = start_studio(&hub);
    let here = kept_here("Studio", "/srv/notes").unwrap();
    std::fs::create_dir_all(&here).unwrap();
    std::fs::write(here.join("list"), "list").unwrap();
    let instance = {
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut("Studio").unwrap();
        host.helper = HostHelper::None;
        host.host_instance_id
    };
    let mut rex = with_studio();
    rex.hosts[0].grants.save_files = true;
    rex.kept.push(RexKept { host: "Studio".into(), there: "/srv/notes".into(), direction: RexSyncDirection::ToHost, ..Default::default() });
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    hub.follow_shared(&rex);
    until(&hub, "the folder didn't wait for the helper", || hub.inner.keeping.lock().unwrap().values().all(|(runner, _)| runner.as_ref().is_some_and(|runner| runner.is_finished())));
    assert!(!there.exists());

    {
        let _in_runtime = hub.rt.enter();
        hub.inner.helper_stands("Studio", instance, Ok(olo_rex_client::helper::Stands::Already), None, false);
    }
    until(&hub, "the folder still waits after the helper came", || there.join("list").exists());

    std::fs::remove_dir_all(&there).unwrap();
    HELPER_THERE.store(false, Ordering::SeqCst);
    hub.state.lock().unwrap().hosts.get_mut("Studio").unwrap().helper = HostHelper::Used;
    hub.retry_kept("Studio", "/srv/notes");
    until(&hub, "the folder was kept without its helper", || matches!(hub.state.lock().unwrap().kept[0].state, KeptState::Failed(_)));
    HELPER_THERE.store(true, Ordering::SeqCst);
    hub.inner.helper_stands("Studio", instance, Ok(olo_rex_client::helper::Stands::Installed { bytes: 1, took: Duration::ZERO }), None, true);
    until(&hub, "the folder still waits after an upgrade", || there.join("list").exists());
}

/// What both sides changed in the same way while Rex was closed is settled.
/// It was still taken for a change on one side: a file deleted on both and
/// then written again on the host was deleted there.
#[test]
fn a_two_way_folder_keeps_what_comes_after_the_same_change_on_both_sides() {
    let Some(hub) = private_hub() else { return };
    if !crate::link::syncs() {
        eprintln!("not tried: this build's helper can't keep folders in step. Install zig and rebuild olo-rex with OLO_REX_LINK_SKIP unset.");
        return;
    }
    let there = start_studio_with_a_folder(&hub, HostHelper::None);
    let name = there.to_str().unwrap();
    let here = kept_here("Studio", name).unwrap();
    let sync = || {
        let spec = kept_spec(&hub.state.lock().unwrap().kept[0]);
        soon(&hub, "the folder took too long", hub.inner.sync_kept("Studio", &spec, true, true, &tokio::sync::Mutex::new(()))).unwrap_or_else(|why| panic!("{why}"));
        let files = |folder: &Path| -> BTreeMap<String, String> {
            std::fs::read_dir(folder).unwrap().map(|file| file.unwrap()).map(|file| (file.file_name().into_string().unwrap(), std::fs::read_to_string(file.path()).unwrap())).collect()
        };
        assert_eq!(files(&here), files(&there), "here and on the host");
        files(&here).into_iter().map(|(name, text)| format!("{name}: {text}")).collect::<Vec<_>>().join(", ")
    };
    let write = |folder: &Path, name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();

    write(&there, "list", "one");
    write(&there, "same", "x");
    assert_eq!(sync(), "list: one, same: x");
    for side in [&here, &there] {
        std::fs::remove_file(side.join("same")).unwrap();
    }
    assert_eq!(sync(), "list: one");
    write(&there, "same", "x");
    assert_eq!(sync(), "list: one, same: x", "written again on the host");

    for side in [&here, &there] {
        write(side, "list", "two");
    }
    assert_eq!(sync(), "list: two, same: x");
    write(&there, "list", "one");
    assert_eq!(sync(), "list: one, same: x", "changed back on the host");

    for side in [&here, &there] {
        write(side, "new", "y");
    }
    assert_eq!(sync(), "list: one, new: y, same: x");
    std::fs::remove_file(here.join("new")).unwrap();
    assert_eq!(sync(), "list: one, same: x", "deleted here");
}

/// The host can end what watches a folder there while Rex stays connected.
/// The folder then stood still, and Sync Now said it was in step.
#[test]
fn a_kept_folder_is_watched_again_after_its_watcher_ends() {
    let Some(hub) = private_hub() else { return };
    if !crate::link::syncs() {
        eprintln!("not tried: this build's helper can't keep folders in step. Install zig and rebuild olo-rex with OLO_REX_LINK_SKIP unset.");
        return;
    }
    let there = start_studio_with_a_folder(&hub, HostHelper::Ready);
    let name = there.to_str().unwrap();
    let here = kept_here("Studio", name).unwrap();
    let state = |wanted: KeptState| hub.state.lock().unwrap().kept[0].state == wanted;
    let comes = |file: &str, late: &str| {
        std::fs::write(there.join(file), file).unwrap();
        until(&hub, late, || here.join(file).exists() && state(KeptState::InStep));
    };
    until(&hub, "the folder wasn't kept", || state(KeptState::InStep));
    comes("one", "the folder isn't watched");

    assert_eq!(unsafe { libc::kill(WATCHER.load(Ordering::SeqCst), libc::SIGKILL) }, 0);
    until(&hub, "the watcher's end wasn't seen", || !state(KeptState::InStep));
    comes("two", "the folder isn't watched again");

    let aside = there.with_extension("aside");
    std::fs::rename(&there, &aside).unwrap();
    until(&hub, "the folder isn't said to be gone", || state(KeptState::Gone));
    std::fs::rename(&aside, &there).unwrap();
    soon(&hub, "the folder took too long", hub.inner.sync_kept_immediate("Studio", name));
    comes("three", "the folder says it is in step, and isn't watched");
}

#[test]
fn a_kept_folder_stops_while_its_host_may_not_send_files() {
    let Some(hub) = private_hub() else { return };
    let mut rex = with_studio();
    rex.hosts[0].grants.save_files = true;
    rex.kept.push(RexKept { host: "Studio".into(), there: "/srv/notes".into(), direction: RexSyncDirection::ToHost, ..Default::default() });
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    // This host takes the connection and never says a word. A sync that
    // nothing stops waits ten seconds for it, then fails without naming the
    // permission.
    let server = hub.rt.block_on(TcpListener::bind(("127.0.0.1", 0))).unwrap();
    reach_studio(&hub, server.local_addr().unwrap());
    hub.follow_shared(&rex);

    let inner = hub.inner.clone();
    let asked = Some(json!({ "args": ["wait", "/srv/notes"] }));
    let syncing = hub.rt.spawn(async move { inner.handle_client_perform("Studio", None, "olo.sync".to_owned(), asked, None, None, None, None).await.unwrap() });
    let _connection = soon(&hub, "the sync never reached its host", server.accept()).unwrap();

    rex.hosts[0].grants.save_files = false;
    hub.follow_shared(&rex);
    let off = "“Send and sync files in Downloads on this computer” is off";
    let held = || matches!(&hub.state.lock().unwrap().kept[0].state, KeptState::Failed(why) if why.contains(off));
    let answer = soon(&hub, "the sync went on without its permission", syncing).unwrap();
    assert!(refused(&answer) && answer["stderr"].as_str().unwrap().contains(off), "{answer}");
    assert!(held());
    // (Sync Now, in the Host window.)
    soon(&hub, "a sync started without its permission", hub.inner.sync_kept_immediate("Studio", "/srv/notes"));
    assert!(held());

    rex.hosts[0].grants.save_files = true;
    hub.follow_shared(&rex);
    until(&hub, "the folder wasn't taken up again", || !held());
}

#[test]
fn a_hosts_forwards_close_while_it_may_not_be_reached() {
    let Some(hub) = private_hub() else { return };
    let mut rex = with_studio();
    rex.hosts[0].grants.forward_ports = true;
    rex.kept_forwards.push(RexKeptForward { host: "Studio".into(), remote_host: "127.0.0.1".into(), remote_port: 5173, made: RexForwardMaker::Agent, ..Default::default() });
    crate::shared::apply(&rex, &mut hub.state.lock().unwrap().settings);
    let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    hub.rt.spawn(async move {
        while let Some((request, reply)) = requests.recv().await {
            let _ = reply.send(if request["method"] == "session.new_block" { json!({ "block_id": "again" }) } else { json!({}) });
        }
    });
    let endpoint = RexEndpoint::Unix(PathBuf::new());
    let mut host = HostRuntime::test_connected("Studio", HashMap::new());
    host.endpoint = Some(endpoint.clone());
    host.control = Some(control.clone());
    host.session_summaries.push(SessionSummary { session_id: "work".into(), label: "Work".into() });
    hub.state.lock().unwrap().hosts.insert("Studio".into(), host);
    let open = |block: &str, port: u16, made: Made| {
        let opening = olo_rex_client::resume_local_forward(control.clone(), endpoint.clone(), "work".into(), block.into(), "127.0.0.1".into(), port, 0);
        let handle = soon(&hub, "the forward never opened", opening).unwrap();
        let (at, stopped) = (handle.local_addr, handle.stopped());
        hub.state.lock().unwrap().forwards.push(ActiveForward::new("Studio", handle, made, false));
        (at, stopped)
    };
    let (theirs, closed) = open("page", 5173, Made::Agent);
    let (own, _still_open) = open("database", 5432, Made::Person);
    hub.follow_shared(&rex);
    let listens = |at: SocketAddr| hub.rt.block_on(tokio::net::TcpStream::connect(at)).is_ok();
    let trouble = |port: &str| crate::panels::port_rows(&hub).into_iter().find(|row| row.port == port).unwrap().trouble;
    assert!(listens(theirs) && listens(own) && trouble("5173").is_none());

    // (Its row says why, whether or not the host has a session to forward
    // from.)
    let sessions = std::mem::take(&mut hub.state.lock().unwrap().hosts.get_mut("Studio").unwrap().session_summaries);
    rex.hosts[0].grants.forward_ports = false;
    hub.follow_shared(&rex);
    soon(&hub, "the host's forward stayed open without its permission", closed);
    assert!(!listens(theirs) && listens(own), "only the forward made for the host closes");
    assert!(trouble("5173").is_some_and(|why| why.contains("“Reach its local servers” is off")) && trouble("5432").is_none());

    hub.state.lock().unwrap().hosts.get_mut("Studio").unwrap().session_summaries = sessions;
    rex.hosts[0].grants.forward_ports = true;
    hub.follow_shared(&rex);
    until(&hub, "the kept forward didn't open again", || hub.state.lock().unwrap().forwards.len() == 2);
    assert!(trouble("5173").is_none());
}
