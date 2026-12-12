mod vault_service_tests {
    use super::*;
    use crate::vault_store::VaultStore;
    use crate::vault_wire;
    use olo_armada_proto::{VaultPrivateImport, VaultShare, VaultStorage};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicI64, Ordering};

    const HANG_GUARD: Duration = Duration::from_secs(30);

    fn login(source: Option<&str>) -> VaultPrivateImport {
        VaultPrivateImport {
            tree_id: "website".into(), title: "Private login".into(), category: "LOGIN".into(), url: None, username: None,
            source_op_ref: source.map(str::to_owned), fields: vec![vault_field("password", "fixture")],
        }
    }

    #[test]
    fn agents_cannot_administer_the_vault_or_choose_how_to_share_an_import() {
        let (eng, _dir) = two_projects();
        let qa = agent_caller(&eng, "website", "qa");
        let refused = |req| ask(&eng, &qa, req).error_code.unwrap_or_default();
        assert_eq!(refused(Request::VaultShare { tree_id: "website".into(), item_ids: vec!["a".into()], share: VaultShare::Off }), "vault_share_is_a_persons");
        assert_eq!(refused(Request::VaultImportPrivate(login(None))), "forbidden");
        assert_eq!(refused(Request::VaultRemoveMany { tree_id: "website".into(), item_ids: vec!["a".into()] }), "forbidden");
        assert_eq!(refused(Request::VaultActivate), "forbidden");
        for how in [VaultShare::Off, VaultShare::Until(i64::MAX)] {
            assert_eq!(refused(login(None).with_share(how)), "vault_forbidden");
        }
    }

    struct Service {
        socket: PathBuf,
        clock: Arc<AtomicI64>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Service {
        fn start(eng: &Arc<ArmadaEngine>, miss_first: bool) -> Self {
            let socket = eng.state_dir.join("v.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let store = VaultStore::open(&eng.state_dir.join("service")).unwrap();
            let clock = Arc::new(AtomicI64::new(now_ms()));
            let time = clock.clone();
            let thread = std::thread::spawn(move || {
                if miss_first {
                    // The daemon reached the socket before the service was ready.
                    drop(listener.accept().unwrap());
                }
                for incoming in listener.incoming() {
                    let stream = incoming.unwrap();
                    if time.load(Ordering::Acquire) == -1 {
                        break;
                    }
                    if miss_first {
                        vault_wire::serve_one(&store, stream).unwrap();
                    } else {
                        vault_wire::serve_with_move_limit(&store, stream, usize::MAX, || time.load(Ordering::Acquire)).unwrap();
                    }
                }
            });
            let service = Self { socket, clock, thread: Some(thread) };
            let pushes = eng.subscribe_push();
            assert!(ask(eng, &CallerContext::operator(), Request::VaultActivate).ok);
            let mut failures = 0;
            loop {
                // A guard against a hung worker. The assertion counts failed starts.
                if let ServerPush::VaultUpdated(snapshot) = pushes.recv_timeout(HANG_GUARD).unwrap()
                    && snapshot.tree_id == "website"
                {
                    match snapshot.storage {
                        VaultStorage::Unavailable => failures += 1,
                        VaultStorage::Service => {
                            assert!(!snapshot.service_update);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            assert_eq!(failures, usize::from(miss_first));
            service
        }
    }

    impl Drop for Service {
        fn drop(&mut self) {
            self.clock.store(-1, Ordering::Release);
            let _ = UnixStream::connect(&self.socket);
            let _ = self.thread.take().unwrap().join();
        }
    }

    #[test]
    fn the_vault_recovers_if_the_service_answers_only_at_the_second_check() {
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let id = vault_add(&eng, &person, "website", "Staging", vec![vault_field("password", "fixture")]).unwrap();
        let _service = Service::start(&eng, true);
        let snapshot = eng.build_vault_snapshot("website", false).unwrap();
        assert_eq!(snapshot.items[0].item_id, id);
    }

    #[test]
    fn an_agent_socket_cannot_subscribe_to_a_persons_vault_summaries() {
        let (eng, _dir) = two_projects();
        let _service = Service::start(&eng, false);
        let its = FromItsRun::start(&eng, "website", "qa");
        let mut agent = its.daemon();
        agent.set_read_timeout(Some(HANG_GUARD)).unwrap();
        agent.write_all(b"SUBSCRIBE_PUSH\n").unwrap();
        let person = CallerContext::operator();
        for source in [None, Some("op://Private/Private login")] {
            assert!(ask(&eng, &person, Request::VaultImportPrivate(login(source))).ok);
        }
        let mut line = String::new();
        BufReader::new(agent).read_line(&mut line).unwrap();
        assert!(!line.contains("Private login"));
        assert!(!serde_json::from_str::<RpcReply>(&line).unwrap().ok);
        for action in ["vault_add", "vault_import"] {
            let entries = eng.db.audit_details(action);
            assert_eq!(entries.len(), 1);
            assert!(!entries[0].to_string().contains("Private login"));
        }
    }

    #[test]
    fn unshared_items_disappear_from_agent_lists_reads_fills_and_ssh_and_expiry_is_announced() {
        use crate::agent_keys::{FAILURE, REQUEST_IDENTITIES, SIGN_REQUEST, put};
        let (eng, _dir) = two_projects();
        let service = Service::start(&eng, false);
        let person = CallerContext::operator();
        let qa = agent_caller(&eng, "website", "qa");
        let Some(ResponseData::VaultItem(login)) = ask(&eng, &person, Request::VaultImportPrivate(login(None))).data else { panic!("private import failed") };
        let id = login.item_id;
        let list = Request::VaultList { tree_id: "website".into(), agent_handle: None, from_shell: false };
        let Some(ResponseData::VaultSnapshot(snapshot)) = ask(&eng, &qa, list).data else { panic!("agent list failed") };
        assert!(snapshot.items.is_empty());
        let read = Request::VaultRead { tree_id: "website".into(), item_id: id.clone(), field: Some("password".into()), screen_id: None, screen_token: None };
        assert_eq!(ask(&eng, &qa, read.clone()).error_code.as_deref(), Some("vault_unshared"));
        assert!(matches!(ask(&eng, &person, read).data, Some(ResponseData::VaultSecret(s)) if s.value == "fixture"));
        let access = VaultAccess { reported_actor: "qa".into(), agent: true };
        assert_eq!(eng.read_vault("website", &id, Some("password"), &access, FieldUse::Fill).unwrap_err().0, "vault_unshared");
        let notices = eng.db.list_events_since("website", 0, &[EventKind::DaemonNotice], 100).unwrap();
        assert_eq!(notices.iter().filter(|e| e.payload["vault_share_refused"] == id).count(), 2);

        let key = vault_add(&eng, &person, "website", "Deploy", vec![vault_field("private_key", olo_ssh_sign::test_keys::RSA_KEY)]).unwrap();
        let mut ssh = ssh_agent_of(&eng, "website", "qa");
        let listed = crate::agent_keys::listed(&ssh(&[REQUEST_IDENTITIES])).unwrap();
        let mut sign = vec![SIGN_REQUEST];
        put(&mut sign, &listed[0].0);
        put(&mut sign, b"session");
        sign.extend_from_slice(&olo_ssh_sign::RSA_SHA2_256.to_be_bytes());
        let share = |item: &str, share| assert!(ask(&eng, &person, Request::VaultShare { tree_id: "website".into(), item_ids: vec![item.into()], share }).ok);
        share(&key, VaultShare::Off);
        assert!(crate::agent_keys::listed(&ssh(&[REQUEST_IDENTITIES])).unwrap().is_empty());
        assert_eq!(ssh(&sign), vec![FAILURE]);

        let pushes = eng.subscribe_push();
        let end = service.clock.load(Ordering::Acquire) + 3_600_000;
        share(&id, VaultShare::Until(end));
        service.clock.store(end, Ordering::Release);
        eng.vault.wake();
        loop {
            if let ServerPush::Event(event) = pushes.recv_timeout(HANG_GUARD).unwrap()
                && event.payload["vault_share_expired"] == id
            {
                assert!(!event.summary.contains("Private login"));
                break;
            }
        }
    }
}
