use super::*;
use olo_keychain::{
    Response,
    app_ssh::{Query, Reply},
    rex::Proof,
};
use olo_kit::app_access::RememberedAccess;
use olo_protocol::{RexHost, RexSettings};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

#[test]
fn hosted_forwarding_requires_both_grants_and_tracks_the_verified_account() {
    // The process chooses its terminal profile and Passwords client once.
    let home = crate::test_dir::new("rex-permit-");
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
        cmd.env_clear().env("OLO_HEADLESS", "1");
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(key, home.path());
        }
    })
    .is_some()
    {
        return;
    }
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
