use super::*;

fn target() -> Scope {
    Scope {
        owner: Owner { installation: [1; 16], epoch: 3, app_id: "studio".into(), app: "Studio".into() },
        hostname: "2001:db8::1".into(),
        port: 3389,
        user: "reader".into(),
        purpose: Purpose::RemoteDesktop { domain: "STUDIO".into(), certificate: [2; 32] },
    }
}

fn pair() -> (UnixStream, UnixStream) {
    let (client, server) = UnixStream::pair().unwrap();
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    }
    (client, server)
}

#[test]
fn one_sign_in_stops_on_cancel_or_revocation_even_after_selection() {
    let scope = target();
    assert_eq!(scope.account(), "STUDIO\\reader");
    assert_eq!(scope.destination(), "[2001:db8::1]:3389");
    for action in ["use", "cancel", "revoke", "drop"] {
        let (client, mut passwords) = pair();
        let stop = client.try_clone().unwrap();
        let text = " synthetic\nentry with spaces ";
        let offered = Credential::new(scope.clone(), text.into()).unwrap();
        let response = Response::AppLogin { reply: Reply::Selected { credential: offered.clone() } };
        assert!(serde_json::to_vec(&response).is_err());
        assert!(!format!("{response:?}").contains("synthetic"));
        send_selected(&passwords, &offered).unwrap();
        let Reply::Selected { credential } = receive(Channel(client), &Query::Use { scope: scope.clone() }).unwrap() else { panic!("no selected login") };
        assert_eq!(credential.scope(), &scope);
        match action {
            "use" => {
                let copy = credential.clone();
                assert_eq!(credential.into_password().unwrap().as_str(), text);
                assert!(matches!(copy.into_password(), Err(Error::Stale)));
            }
            "drop" => drop(credential),
            _ => {
                let canceled = if action == "cancel" { &stop } else { &passwords };
                canceled.shutdown(Shutdown::Both).unwrap();
                assert!(matches!(credential.into_password(), Err(Error::Stale)));
            }
        }
        // The Passwords watcher must finish even if the caller still
        // holds the extra cancellation handle.
        assert_eq!(passwords.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn an_unsent_sign_in_distinguishes_a_stopped_caller_from_an_unavailable_reader() {
    let request = Request::AppLogin { query: Query::Use { scope: target() } };
    let (client, mut server) = pair();
    assert!(matches!(ask(Channel(client), &request, |stop| stop.shutdown(Shutdown::Both).unwrap()), Err(Error::Canceled)));
    assert_eq!(server.read(&mut [0]).unwrap(), 0);

    let (client, server) = pair();
    server.shutdown(Shutdown::Read).unwrap();
    assert!(matches!(ask(Channel(client), &request, drop), Err(Error::Unavailable)));

    // Keep the reader alive but leave no room for the first request.
    let (mut client, reader) = pair();
    rustix::net::sockopt::set_socket_send_buffer_size(&client, 4096).unwrap();
    client.set_write_timeout(Some(Duration::from_millis(1))).unwrap();
    let error = client.write_all(&[0; 16384]).unwrap_err();
    assert!(matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
    assert!(matches!(ask(Channel(client), &request, drop), Err(Error::Unavailable)));
    drop(reader);
}

#[test]
fn a_stalled_sign_in_is_distinct_from_canceling_the_chooser() {
    let query = Query::Use { scope: target() };
    let (client, mut server) = pair();
    client.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
    assert!(matches!(receive(Channel(client), &query), Err(Error::Unavailable)));
    assert_eq!(server.read(&mut [0]).unwrap(), 0);

    // The approval header arrived, but the body stalled. A nonblocking
    // read produces the same WouldBlock without a five-second wait.
    let (client, mut server) = pair();
    let header = serde_json::to_vec(&Selected { scope: target(), bytes: 4 }).unwrap();
    server.write_all(&[0]).unwrap();
    server.write_all(&(header.len() as u16).to_be_bytes()).unwrap();
    server.write_all(&header).unwrap();
    client.set_nonblocking(true).unwrap();
    assert!(matches!(receive(Channel(client), &query), Err(Error::Unavailable)));
    assert_eq!(server.read(&mut [0]).unwrap(), 0);

    let (client, mut server) = pair();
    writeln!(server, "{}", serde_json::to_string(&Response::AppLogin { reply: Reply::Canceled }).unwrap()).unwrap();
    assert!(matches!(receive(Channel(client), &query), Err(Error::Canceled)));
    let (client, server) = pair();
    server.shutdown(Shutdown::Both).unwrap();
    assert!(matches!(receive(Channel(client), &query), Err(Error::Canceled)));
}

#[test]
fn app_login_checks_the_exact_connection_and_rejects_a_forwarded_caller() {
    let scope = target();
    let ask = Query::Use { scope: scope.clone() };
    let request = Request::AppLogin { query: ask.clone() };
    let mut raw = serde_json::to_value(&request).unwrap();
    assert!(matches!(serde_json::from_value::<Request>(raw.clone()), Ok(Request::AppLogin { .. })));
    raw["query"]["Use"]["item"] = "unrequested".into();
    assert!(serde_json::from_value::<Request>(raw).is_err());
    let mut ssh = scope.clone();
    ssh.purpose = Purpose::RexSsh { host_id: "build".into(), host_key: [4; 32] };
    let mut raw = serde_json::to_value(Request::AppLogin { query: Query::Use { scope: ssh } }).unwrap();
    assert!(serde_json::from_value::<Request>(raw.clone()).is_ok());
    raw["query"]["Use"]["scope"]["purpose"]["RexSsh"]["host_key"] = serde_json::to_value([0u8; 32]).unwrap();
    assert!(serde_json::from_value::<Request>(raw).is_err());

    let (caller, remote) = pair();
    let (local, reply) = Incoming::local(request, "olo-otalk".into(), std::process::id() as i32).unwrap();
    reply.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let forwarded = local.forwarded(Arc::new(caller));
    assert!(!forwarded.app_login_peer());
    let selected = Credential::new(scope.clone(), "synthetic".into()).unwrap();
    forwarded.reply(Response::AppLogin { reply: Reply::Selected { credential: selected } });
    assert!(matches!(super::super::read_reply(&reply), Some(Response::Declined)));
    drop(remote);

    let mut revision = scope.clone();
    revision.owner.epoch += 1;
    let mut changed = scope.clone();
    changed.purpose = Purpose::RemoteDesktop { domain: "STUDIO".into(), certificate: [3; 32] };
    for other in [revision, changed, Scope { user: "other".into(), ..scope.clone() }, Scope { port: 3390, ..scope.clone() }] {
        let (client, server) = pair();
        let selected = Credential::new(other, "synthetic".into()).unwrap();
        send_selected(&server, &selected).unwrap();
        assert!(matches!(receive(Channel(client), &ask), Err(Error::Stale)));
    }
    let (client, mut server) = pair();
    server.write_all(&[0, 255, 255]).unwrap();
    assert!(matches!(receive(Channel(client), &ask), Err(Error::Invalid)));
}

#[test]
fn review_keeps_older_permissions_revocable_only_in_their_installation() {
    let mut scope = target();
    let owner = scope.owner.clone();
    scope.owner.epoch -= 1;
    scope.purpose = Purpose::Database { engine: Engine::PostgreSql, database: "Library".into() };
    let row = Grant { id: [9; 16], scope, login: "Reading".into() };
    let review = Query::Review { owner: owner.clone() };
    let check = |query: &Query, response: Reply| {
        let (client, mut server) = pair();
        let bytes = serde_json::to_vec(&Response::AppLogin { reply: response }).unwrap();
        server.write_all(&bytes).unwrap();
        server.write_all(b"\n").unwrap();
        receive(Channel(client), query)
    };
    let list = |g: Grant| check(&review, Reply::Review { grants: vec![g] });
    assert!(matches!(list(row.clone()), Ok(Reply::Review { grants }) if grants == [row.clone()]));
    let mut other = row.clone();
    other.scope.owner.installation = [2; 16];
    assert!(matches!(list(other), Err(Error::Invalid)));
    assert!(matches!(list(Grant { login: "Display\u{202e}name".into(), ..row.clone() }), Err(Error::Invalid)));
    assert!(matches!(check(&review, Reply::Revoked), Err(Error::Invalid)));
    assert!(matches!(check(&Query::Revoke { owner, grant: row.id }, Reply::Revoked), Ok(Reply::Revoked)));
}
