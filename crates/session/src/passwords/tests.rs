use super::*;
use olo_protocol::passwords_link::{Message, Role};

#[test]
fn session_exec_keeps_the_live_pair_and_can_replace_either_child() {
    let (a, server) = Link::local_pair().unwrap();
    let (b, passwords) = Link::local_pair().unwrap();
    Link::introduce(&a, &b, 4).unwrap();
    let first = server.accept(Role::Server).unwrap();
    let other = passwords.accept(Role::Passwords).unwrap();
    let links = Links { server: Some(a), passwords: Some(b), connection: 4, ..Default::default() };
    let saved = links.save().unwrap();
    drop(links);
    let here = std::process::id() as i32;
    let resumed = Links::restore(saved, here, here).unwrap();
    other.send(Message::Check(8)).unwrap();
    assert!(matches!(first.receive(), Ok(Message::Check(8))));
    let (Some(a), Some(b)) = (resumed.server, resumed.passwords) else { panic!("session exec lost the control links") };
    Link::introduce(&a, &b, resumed.connection + 1).unwrap();
    assert_eq!(server.accept(Role::Server).unwrap().connection(), 5);
    assert_eq!(passwords.accept(Role::Passwords).unwrap().connection(), 5);
}

fn packet(peer: &Link, role: Role) -> Control {
    const HANG_GUARD_MS: i32 = 75_000;
    let mut fd = libc::pollfd { fd: peer.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: the live descriptor belongs to peer.
    assert_eq!(unsafe { libc::poll(&mut fd, 1, HANG_GUARD_MS) }, 1, "hang guard waiting for the session");
    peer.control(role).unwrap()
}

fn pair() -> (Links, Link, Link) {
    let (a, server) = Link::local_pair().unwrap();
    let (b, passwords) = Link::local_pair().unwrap();
    let mut links = Links { server: Some(a), passwords: Some(b), connection: 4, ..Default::default() };
    server.online(Role::Server, 4).unwrap();
    passwords.online(Role::Passwords, 4).unwrap();
    passwords.request_upgrade(4).unwrap();
    assert!(links.requests());
    (links, server, passwords)
}

// Only the decision runs here. The process id identifies our local
// sockets across save and restore. No program is started or signalled.
fn with_server(check: impl FnOnce(&mut crate::Session, Link, Instant)) {
    let dir = crate::test_dir::with_limit("out-", 80);
    let here = std::process::id() as i32;
    let agent = crate::Child::started(vec!["olo-passwords".into(), "--agent".into()], here);
    let mut session = crate::service_restart_tests::with_service(dir.path(), agent);
    session.real = true;
    let (links, server, _passwords) = pair();
    session.links = links;
    check(&mut session, server, Instant::now());
}

// A sibling test can fork with a copy of the socket before exec. End
// the simulated server's writes on every copy before advancing its clock.
fn close_server(server: Link) {
    // SAFETY: server owns the control socket throughout this call.
    assert_eq!(unsafe { libc::shutdown(server.as_fd().as_raw_fd(), libc::SHUT_WR) }, 0);
}

#[test]
fn server_control_loss_leaves_log_out_and_crashes_to_the_reaper() {
    for status in [0, 1 << 8, libc::SIGABRT] {
        with_server(|session, server, now| {
            close_server(server);
            session.links.requests_at(|| now);
            assert!(session.links.needs_server());
            assert!(!session.take_server_reload(now));
            assert!(!session.take_server_reload(now + Duration::from_secs(5) - Duration::from_nanos(1)));
            if status == 0 {
                assert_eq!(session.server_exit(status, now + Duration::from_secs(5)), crate::ServerExit::LogOut);
                assert_eq!(session.server.restarts, 0);
            } else {
                for count in 1..=crate::CRASH_LIMIT {
                    assert_eq!(session.server_exit(status, now + Duration::from_secs(5)), crate::ServerExit::Restart);
                    assert_eq!(session.server.restarts as usize, count);
                    assert_eq!(std::mem::take(&mut session.rescue_next), count >= crate::RESCUE_AFTER);
                }
                assert_eq!(session.server_exit(status, now + Duration::from_secs(5)), crate::ServerExit::GiveUp);
            }
        });
    }
}

#[test]
fn server_control_loss_waits_for_an_agent_and_reloads_only_once() {
    with_server(|session, server, now| {
        close_server(server);
        session.links.requests_at(|| now);
        session.shell[0].held = Some(crate::Held::Stopped);
        assert!(!session.take_server_reload(now + Duration::from_secs(5)));
        session.shell[0].held = None;
        assert!(session.take_server_reload(now + Duration::from_secs(5)));
        assert!(!session.take_server_reload(now + Duration::from_secs(10)));
    });
}

#[test]
fn server_control_loss_never_reloads_during_shutdown() {
    with_server(|session, server, now| {
        close_server(server);
        session.links.requests_at(|| now);
        assert!(session.passwords_agent().is_some());
        session.stopping = true;
        assert!(!session.take_server_reload(now + Duration::from_secs(5)));
    });
}

#[test]
fn server_control_loss_is_cancelled_by_a_new_control() {
    with_server(|session, server, now| {
        let _inherited = server.as_fd().try_clone_to_owned().unwrap();
        close_server(server);
        session.links.requests_at(|| now);
        assert_eq!(session.links.lost_server, Some(now));
        let (control, new_server) = Link::local_pair().unwrap();
        session.links.server = Some(control);
        assert!(!session.take_server_reload(now + Duration::from_secs(5)));
        // The new control never announced Ready.
        close_server(new_server);
        session.links.requests_at(|| now + Duration::from_secs(5));
        assert!(!session.take_server_reload(now + Duration::from_secs(10)));
    });
}

#[test]
fn server_control_loss_on_either_side_of_exec_allows_time_to_exit() {
    for before in [true, false] {
        with_server(|session, server, now| {
            close_server(server);
            if before {
                session.links.requests_at(|| now);
            }
            let here = std::process::id() as i32;
            let saved = session.links.save().unwrap();
            session.links = Links::resume(Ok(Some(saved)), here, here, false).0;
            let resumed = now + Duration::from_secs(2);
            session.links.resume_server(resumed);
            session.links.requests_at(|| resumed);
            assert!(!session.take_server_reload(resumed + Duration::from_secs(4)));
            assert!(session.take_server_reload(resumed + Duration::from_secs(5)));
        });
    }
}

#[test]
fn a_broken_pair_gets_one_replacement_and_late_reports_cannot_retire_it() {
    let (mut links, server, passwords) = pair();
    passwords.lost(4).unwrap();
    passwords.lost(4).unwrap();
    assert!(!links.requests());
    let fresh = server.accept(Role::Server).unwrap();
    let client = passwords.accept(Role::Passwords).unwrap();
    let number = client.connection();
    assert!(number > 4);
    passwords.online(Role::Passwords, number).unwrap();
    passwords.lost(4).unwrap();
    passwords.request_upgrade(number).unwrap();
    assert!(!links.requests(), "the replacement server has yet to answer");
    server.online(Role::Server, number).unwrap();
    assert!(links.requests(), "lost the queued upgrade");
    client.send(Message::Check(11)).unwrap();
    assert!(matches!(fresh.receive(), Ok(Message::Check(11))));
    assert!(matches!(server.control(Role::Server), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn an_aborted_upgrade_restores_private_checks_on_a_fresh_pair() {
    let (mut links, server, passwords) = pair();
    let child = std::thread::spawn(move || {
        for (role, peer) in [(Role::Server, &server), (Role::Passwords, &passwords)] {
            let Control::Change(x, Phase::Begin, None) = packet(peer, role) else { panic!("expected Begin") };
            peer.change(role, x, Phase::Prepared, None).unwrap();
        }
        (server, passwords)
    });
    let transfer = links.begin(Role::Passwords, std::process::id() as i32).unwrap();
    let (server, passwords) = child.join().unwrap();
    links.abort(&transfer);
    for (role, peer) in [(Role::Server, &server), (Role::Passwords, &passwords)] {
        assert!(matches!(packet(peer, role), Control::Change(_, Phase::Abort, None)));
    }
    let fresh = server.accept(Role::Server).expect("Abort left the server without a pair");
    let client = passwords.accept(Role::Passwords).unwrap();
    assert!(fresh.connection() > transfer.change.new);
    client.send(Message::Check(42)).unwrap();
    assert!(matches!(fresh.receive(), Ok(Message::Check(42))));
}

#[test]
fn an_invalid_packet_during_reload_retires_the_control() {
    let (mut links, server, passwords) = pair();
    let child = std::thread::spawn(move || {
        let Control::Change(change, Phase::Begin, _) = packet(&server, Role::Server) else { panic!("expected Begin") };
        server.send(Message::Ready).unwrap();
        assert!(matches!(packet(&passwords, Role::Passwords), Control::Change(x, Phase::Begin, _) if x == change));
        assert!(matches!(packet(&passwords, Role::Passwords), Control::Change(x, Phase::Abort, _) if x == change));
        assert!(server.online(Role::Server, 4).is_err(), "bad packet left the control open");
    });
    assert!(links.begin(Role::Passwords, std::process::id() as i32).is_err());
    child.join().unwrap();
}

#[test]
fn either_exit_interrupts_a_join_with_no_reply_from_the_other_child() {
    for leaving in [Role::Server, Role::Passwords] {
        let (mut links, server, passwords) = pair();
        let run = move |peer: Link, role| {
            let Control::Change(x, Phase::Begin, None) = packet(&peer, role) else { panic!("expected Begin") };
            peer.change(role, x, Phase::Prepared, None).unwrap();
            assert!(matches!(packet(&peer, role), Control::Change(_, Phase::Replace, None)));
            let Control::Pair(_direct) = packet(&peer, role) else { panic!("expected the replacement pair") };
            if role == leaving {
                peer.change(role, x, Phase::Joined, None).unwrap();
                return;
            }
            // Keep the control open but never answer. The session must
            // see the other child's exit and cancel this transfer.
            assert!(matches!(packet(&peer, role), Control::Change(y, Phase::Abort, None) if x == y));
        };
        let a = std::thread::spawn(move || run(server, Role::Server));
        let b = std::thread::spawn(move || run(passwords, Role::Passwords));
        let mut transfer = links.begin(Role::Passwords, std::process::id() as i32).unwrap();
        let result = transfer.complete(&mut links);
        links.abort(&transfer);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe, "the session missed the child's exit");
    }
}

#[test]
fn both_children_must_join_before_the_session_commits() {
    for lost in [false, true] {
        let (mut links, server, passwords) = pair();
        let run = move |peer: Link, role| {
            let Control::Change(change, Phase::Begin, None) = packet(&peer, role) else { panic!("expected Begin") };
            peer.change(role, change, Phase::Prepared, None).unwrap();
            assert!(matches!(packet(&peer, role), Control::Change(x, Phase::Replace, None) if x == change));
            let Control::Pair(fresh) = packet(&peer, role) else { panic!("no direct pair") };
            assert_eq!(fresh.connection(), 5);
            if lost && role == Role::Passwords {
                return;
            }
            peer.change(role, change, Phase::Joined, None).unwrap();
            let expected = if lost { Phase::Abort } else { Phase::Commit };
            assert!(matches!(packet(&peer, role), Control::Change(x, phase, None) if x == change && phase == expected));
        };
        let a = std::thread::spawn(move || run(server, Role::Server));
        let b = std::thread::spawn(move || run(passwords, Role::Passwords));
        let transfer = links.begin(Role::Passwords, std::process::id() as i32).unwrap();
        links.finish(transfer);
        a.join().unwrap();
        b.join().unwrap();
    }
}

#[test]
fn a_server_can_be_replaced_while_passwords_is_dormant() {
    let (mut links, server, passwords) = pair();
    links.passwords_online = false;
    let old = std::thread::spawn(move || {
        let Control::Change(x, Phase::Begin, None) = packet(&server, Role::Server) else { panic!("expected Begin") };
        let record = x.record(Role::Server, b"manual", None).unwrap();
        server.change(Role::Server, x, Phase::Prepared, Some(record.as_fd())).unwrap();
        server
    });
    let transfer = links.begin(Role::Server, std::process::id() as i32).unwrap();
    // Keep the server alive until the session has read Prepared. Another
    // test may have forked and still hold a copy of the socket until exec.
    let old = old.join().unwrap();
    close_server(old);
    assert!(links.server_finished());
    let (new, server) = Link::local_pair().unwrap();
    links.server = Some(new);
    let child = std::thread::spawn(move || {
        let Control::Change(x, Phase::Replace, Some(fd)) = packet(&server, Role::Server) else { panic!("missing server record") };
        assert!(*x.open(Role::Server, fd).unwrap().0 == b"manual");
        assert!(matches!(packet(&server, Role::Server), Control::Pair(link) if link.connection() == x.new));
        server.change(Role::Server, x, Phase::Joined, None).unwrap();
        assert!(matches!(packet(&server, Role::Server), Control::Change(y, Phase::Commit, None) if y == x));
    });
    links.finish(transfer);
    child.join().unwrap();
    assert_eq!(passwords.accept(Role::Passwords).unwrap().connection(), 5);
    assert!(matches!(passwords.control(Role::Passwords), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}
