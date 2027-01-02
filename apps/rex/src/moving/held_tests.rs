//! A host that a move stops, as a client sees it that doesn't make the move.
//! That can be a personal app's. On a real host, connecting while its Rex
//! server is stopped starts that again. Here the server keeps running behind
//! a relay, which counts connections.

use std::sync::atomic::AtomicUsize;

use olo_rex_client::provision::{Failed, Ran};
use tokio::net::{UnixListener, UnixStream};

use super::*;
use crate::{
    alternate::tests::{own, until},
    attention::Target,
    hub::{HostConnState, HubNotice},
};

#[allow(clippy::duplicate_mod)] // (The hub's tests have it too.)
#[path = "../../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;

#[allow(dead_code)] // (Shared: this uses some of it.)
#[path = "../../../../crates/rex-manage/src/open/stand_in.rs"]
mod stand_in;

/// What a host is asked to run.
#[derive(Default)]
struct Host(Vec<String>);

impl Runner for Host {
    async fn run(&mut self, _: bool, command: &str, _: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
        assert!(held("build").is_some(), "no client could know of it yet: {command}");
        self.0.push(command.to_owned());
        let output = if command.contains("move stop") { r#"{"left":[{"name":"postgres"}]}"# } else { "" };
        Ok(Ran { status: Some(0), output: output.into(), ..Ran::default() })
    }
}

/// Rex can close, or something there can refuse to end, when some of the old
/// host is stopped already.
#[test]
fn a_stop_that_ended_halfway_can_be_undone() {
    if !own(|_| {}) {
        return;
    }
    let Stage::Confirm { mut plan, .. } = demo("confirm").unwrap().stage else { unreachable!() };
    plan.from.tools = vec!["systemctl".into()];
    assert!(show_demo("switching"));
    {
        let mut live = live();
        let journal = &mut live.as_mut().unwrap().journal;
        journal.plan = (*plan).clone();
        journal.done = vec!["kept".into(), "pass1".into()];
    }
    let hub = RexHub::test_offline(|_| {});
    let (mut source, mut dest) = (Host::default(), Host::default());
    let (_, why) = hub.rt.block_on(stop_source(&hub, 0, &mut source, &plan)).unwrap_err();
    assert!(why.contains("postgres"), "{why}");

    *live() = None;
    assert!(resume_unfinished(false));
    assert!(matches!(current().unwrap().stage, Stage::Failed { stopped: true, undoing: false, .. }), "the page doesn't offer to undo it");
    let journal = journal_of(0).unwrap();
    hub.rt.block_on(undo(&hub, &journal, &mut source, &mut dest)).unwrap();
    assert!(source.0.iter().any(|c| c.contains("enable --now rex.socket")), "the old host's server wasn't started again: {:?}", source.0);
    assert!(!dest.0.iter().any(|c| c.contains("take-keys")), "the move hadn't given the new host any keys yet: {:?}", dest.0);
}

/// The way to the old host.
#[derive(Default)]
struct Way {
    made: AtomicUsize,
    open: AtomicUsize,
}

impl Way {
    async fn carry(self: Arc<Self>, listener: UnixListener, server: PathBuf) {
        while let Ok((mut client, _)) = listener.accept().await {
            self.made.fetch_add(1, Ordering::SeqCst);
            self.open.fetch_add(1, Ordering::SeqCst);
            let (way, server) = (self.clone(), server.clone());
            tokio::spawn(async move {
                let mut server = UnixStream::connect(server).await.unwrap();
                let (mut asks, mut hears) = client.split();
                let (mut says, mut takes) = server.split();
                tokio::select! {
                    _ = tokio::io::copy(&mut asks, &mut takes) => {}
                    _ = tokio::io::copy(&mut says, &mut hears) => {}
                }
                way.open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }

    fn made(&self) -> usize {
        self.made.load(Ordering::SeqCst)
    }
}

/// Another client, which moves the account on Build to Big Box.
/// All that this one sees of it is on disk.
struct Mover {
    lock: Arc<File>,
    journal: Journal,
}

impl Mover {
    fn stops_the_host() -> Self {
        let journal = Journal { id: new_id(), source: "build".into(), source_label: "Build".into(), dest: "big-box".into(), dest_label: "Big Box".into(), ..Journal::default() };
        let mut mover = Self { lock: share().unwrap(), journal };
        mover.does("stopping");
        mover
    }

    fn does(&mut self, step: &str) {
        self.journal.done.push(step.into());
        save(&self.journal).unwrap();
    }

    fn finishes(mut self) {
        self.journal.finished = true;
        save(&self.journal).unwrap();
        forget_journal(&self.journal.id);
    }
}

/// This client, connected to Build, where a terminal is open.
struct Client {
    hub: Arc<RexHub>,
    way: Arc<Way>,
    said: Arc<AtomicUsize>,
}

impl Client {
    /// Runs `test`, unless there is no Rex server to run it with.
    fn run(test: impl FnOnce(&Self)) {
        // (The Move page opens in this one, if it does.)
        stand_in::program("olo-preferences", "");
        let said = Arc::new(AtomicUsize::new(0));
        let notes = said.clone();
        let hub = RexHub::start(Default::default(), Default::default(), None, None, move |notice| {
            if matches!(notice, HubNotice::Attention { target: Target::Host(host), .. } if host == "build") {
                notes.fetch_add(1, Ordering::SeqCst);
            }
        });
        let client = Self { hub, way: Arc::default(), said };
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap().block_on(async {
            let Some(server) = scratch::Scratch::start().await.unwrap() else { return };
            let path = olo_xdg::runtime_dir().join("build.sock");
            tokio::spawn(client.way.clone().carry(UnixListener::bind(&path).unwrap(), server.sock.clone()));
            client.hub.add_and_connect_host("build".into(), "Build".into(), format!("unix://{}", path.display()), false);
            client.is_connected().session_create(Some("work"), None).await.unwrap();
            until("the terminal there", || client.hub.state.lock().unwrap().blocks.values().any(|b| b.lock().unwrap().input_ready).then_some(()));
            test(&client);
        });
    }

    fn is_connected(&self) -> olo_rex_client::ControlClient {
        until("the host to be connected", || control(&self.hub, "build"))
    }

    fn stands(&self) -> HostConnState {
        self.hub.state.lock().unwrap().hosts["build"].conn_state.clone()
    }

    /// Waits for it to let go of the host and to say why. How many
    /// connections it has made up to then.
    fn waits(&self) -> usize {
        until("its connections to end", || (self.way.open.load(Ordering::SeqCst) == 0).then_some(()));
        let moved = HostConnState::Reconnecting { attempt: 1, last_error: "It is being moved to Big Box.".into() };
        until("the reason", || (self.stands() == moved).then_some(()));
        self.way.made()
    }

    /// The network comes back. It reaches nothing that the person let go of.
    fn network_returns(&self) {
        olo_net::pretend_change(true, None);
        assert!(crate::hub::let_go().contains(&"build".to_owned()), "the network's return took the host up again");
    }
}

#[test]
fn a_client_leaves_a_host_alone_that_another_one_moves_and_is_back_after_an_undo() {
    if !own(|_| {}) {
        return;
    }
    Client::run(|client| {
        let mut mover = Mover::stops_the_host();
        let made = client.waits();
        client.network_returns();
        // The person's own Connect waits as well, while the other client is
        // at work there.
        client.hub.connect_host("build");
        until("Connect to be answered", || crate::hub::let_go().contains(&"build".to_owned()).then_some(()));
        assert_eq!(client.waits(), made, "a connection would have started the server again");

        mover.does("undoing");
        until("this client to hear of the undo", || follow_held().borrow().iter().any(|h| h.undoing).then_some(()));
        assert_eq!(client.way.made(), made);
        mover.finishes();
        client.is_connected();
        assert_eq!(client.said.load(Ordering::SeqCst), 0, "a move isn't a lost connection");
    });
}

#[test]
fn an_account_that_moved_stays_let_go_of_and_an_abandoned_move_is_taken_up() {
    if !own(|_| {}) {
        return;
    }
    Client::run(|client| {
        let mover = Mover::stops_the_host();
        let made = client.waits();
        mover.finishes();
        until("the move to be over", || (client.stands() == HostConnState::Disconnected).then_some(()));
        client.network_returns();
        assert_eq!(client.way.made(), made);

        // The files are still there, so a person can want that host.
        client.hub.connect_host("build");
        client.is_connected();
        let mover = Mover::stops_the_host();
        let made = client.waits();
        assert_eq!(stand_in::started(), "", "the other client has the page");
        drop(mover.lock);
        let page = stand_in::starts();
        assert!(page.starts_with("olo-preferences|") && page.ends_with("|--tab|move"), "{page}");
        assert!(matches!(current().unwrap().stage, Stage::Failed { stopped: true, .. }));
        client.network_returns();
        assert_eq!(client.waits(), made);
        // Nobody works on it now. An undo never succeeds if the new host is
        // gone, and the person still gets at this one.
        client.hub.connect_host("build");
        client.is_connected();
    });
}
