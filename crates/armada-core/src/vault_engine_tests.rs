mod vault_service_tests {
    use super::*;
    use crate::vault_store::VaultStore;
    use crate::vault_wire;
    use olo_armada_proto::{VaultPrivateImport, VaultShare, VaultStorage};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

    const HANG_GUARD: Duration = Duration::from_secs(30);

    fn login(source: Option<&str>) -> VaultPrivateImport {
        VaultPrivateImport {
            tree_id: "website".into(), title: "Private login".into(), category: "LOGIN".into(), url: None, username: None,
            source_op_ref: source.map(str::to_owned), fields: vec![vault_field("password", "fixture")],
        }
    }

    #[test]
    fn a_vault_add_cannot_leave_an_item_for_a_future_project() {
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        for service in [false, true] {
            let _service = service.then(|| Service::start(&eng, false));
            let mut item = login(None);
            item.tree_id = "not-created".into();
            let refused = ask(&eng, &person, item.request(true));
            assert_eq!(refused.error_code.as_deref(), Some("not_found"));
            assert!(eng.db.list_vault_items("not-created").unwrap().is_empty());
        }
    }

    #[test]
    fn managed_integration_stops_using_a_field_when_its_share_ends() {
        use olo_armada_proto::integrations::{Auth, Binding, Mcp, Scope, Transport};
        let (eng, dir) = two_projects();
        let _service = Service::start(&eng, false);
        let person = CallerContext::operator();
        let Some(ResponseData::VaultItem(item)) = ask(&eng, &person, Request::VaultImportPrivate(login(None))).data else { panic!() };
        let call = |change| ask(&eng, &person, Request::Mcp { tree_id:"website".into(), scope:Scope::Project, change });
        let bind = |field: &str| call(Mcp::Add {
            name:"local".into(), harnesses:vec![CliKind::Codex],
            transport: Transport::Http { url:"http://127.0.0.1:1/demo".into(),
                auth:Auth::VaultHeader {header:"X-Demo".into(),binding:Binding {item_id:item.item_id.clone(),field:field.into(),by_project:Default::default()}} },
        });
        let share = |share| assert!(ask(&eng,&person,Request::VaultShare {tree_id:"website".into(),item_ids:vec![item.item_id.clone()],share}).ok);
        assert!(!bind("password").ok);
        share(VaultShare::On);
        assert!(!bind("missing").ok);
        assert!(bind("password").ok);
        share(VaultShare::Off);
        assert!(!call(Mcp::Test { name:"local".into() }).ok);
        let agent = eng.db.get_agent("website","qa").unwrap();
        let mut args = vec!["codex".into()];
        assert!(eng.managed_servers(&agent,&crate::engine::integrations::Launch::only(&dir.join("unused")),&mut args).is_err());
        assert_eq!(args,["codex"]);
    }

    #[test]
    fn agents_cannot_administer_the_vault_or_choose_how_to_share_an_import() {
        let (eng, _dir) = two_projects();
        let qa = agent_caller(&eng, "website", "qa");
        let refused = |req| ask(&eng, &qa, req).error_code.unwrap_or_default();
        assert_eq!(refused(Request::VaultShare { tree_id: "website".into(), item_ids: vec!["a".into()], share: VaultShare::Off }), "vault_share_is_a_persons");
        assert!(ask(&eng, &qa, login(None).request(true)).ok);
        assert_eq!(refused(login(Some("op://Private/Login")).request(true)), "vault_forbidden");
        assert_eq!(refused(Request::VaultImportPrivate(login(None))), "forbidden");
        assert_eq!(refused(Request::VaultPut { item: login(None), options: Default::default() }), "forbidden");
        // (An attachment's parts are held in the daemon's memory: a person's to send.)
        let part = Request::VaultFilePart { upload: "u".into(), index: 0, last: true, data: olo_armada_proto::VaultFileData::encode(b"x") };
        assert_eq!(refused(part), "forbidden");
        assert_eq!(refused(Request::VaultImportWhole { item: login(None), shared: true, options: None, files: Vec::new() }), "forbidden");
        assert_eq!(refused(Request::VaultRemoveMany { tree_id: "website".into(), item_ids: vec!["a".into()] }), "forbidden");
        let reserve = Request::VaultReserve { tree_id: "website".into(), item_id: "a".into(), role: olo_armada_proto::VaultReleaseRole::Crx };
        assert_eq!(refused(reserve), "forbidden");
        assert_eq!(refused(Request::VaultActivate), "forbidden");
        for how in [VaultShare::Off, VaultShare::Until(i64::MAX)] {
            assert_eq!(refused(login(None).with_share(how)), "vault_forbidden");
        }
    }

    /// An app from before this one sends a secret `username` field's value as the item's
    /// username too: the Vault keeps and lists none, set up or not, and an item kept so
    /// before is listed without it. (Fault: it was in plain text in every list of the
    /// Vault, which the project's agents read, and in the daemon's database.)
    #[test]
    fn a_secret_username_is_in_no_list_of_the_vault() {
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let secret = || VaultPrivateImport { username: Some("tok-1".into()), fields: vec![vault_field("username", "tok-1")], ..login(None) };
        let listed = |reply: RpcReply| serde_json::to_string(&reply).unwrap();
        let list = || ask(&eng, &person, Request::VaultList { tree_id: "website".into(), agent_handle: None, from_shell: false });
        for set_up in [false, true] {
            let _service = set_up.then(|| Service::start(&eng, false));
            let added = ask(&eng, &person, secret().request(true));
            assert!(added.ok, "{:?}", added.error);
            assert!(!listed(added).contains("tok-1") && !listed(list()).contains("tok-1"), "set up: {set_up}: the secret is listed");
            if !set_up {
                // (Kept so by the daemon before this one.)
                let db = rusqlite::Connection::open(eng.state_dir.join("armada.db")).unwrap();
                assert_eq!(db.execute("UPDATE vault_items SET username = 'tok-1'", []).unwrap(), 1);
                assert!(!listed(list()).contains("tok-1"), "one kept before is listed with it");
                let item_id = eng.build_vault_snapshot("website", false).unwrap().items[0].item_id.clone();
                let outline = ask(&eng, &person, Request::VaultOutline { tree_id: "website".into(), item_id: item_id.clone() });
                assert!(outline.ok && !listed(outline).contains("tok-1"), "its outline has it");
                assert!(ask(&eng, &person, Request::VaultRemoveMany { tree_id: "website".into(), item_ids: vec![item_id] }).ok);
            }
        }
    }

    /// Items imported one by one into a Vault not set up are each opened once to see whether
    /// their username is a secret, however often the Vault is listed after; one that changes
    /// is looked at again, and one that can't be opened stays without. (Fault: every item
    /// was opened for every list of the Vault, so the thousandth import opened a thousand.)
    #[test]
    fn a_legacy_vaults_items_are_opened_once_for_their_usernames() {
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let opened = || {
            let backend = eng.vault.backend.read().unwrap();
            let Backend::Legacy(crypto) = &*backend else { panic!("the Vault is set up") };
            crypto.opened.load(Ordering::Relaxed)
        };
        let names = || eng.build_vault_snapshot("website", false).unwrap().items.into_iter().map(|i| i.username).collect::<Vec<_>>();
        let plain = || VaultPrivateImport { username: Some("sam".into()), ..login(None) };
        for _ in 0..12 {
            assert!(ask(&eng, &person, plain().request(true)).ok);
        }
        assert_eq!(names(), vec![Some("sam".to_owned()); 12]);
        assert_eq!(opened(), 12, "12 items, imported one by one");

        // (One changed, and to what can't be opened.)
        let db = rusqlite::Connection::open(eng.state_dir.join("armada.db")).unwrap();
        db.execute_batch("UPDATE vault_items SET enc_fields = x'00', updated_at = updated_at + 1 WHERE item_id = (SELECT min(item_id) FROM vault_items)").unwrap();
        for _ in 0..3 {
            assert_eq!(names().iter().filter(|name| name.is_none()).count(), 1, "one item that can't be opened");
        }
        assert_eq!(opened(), 13, "the one that changed, once");
    }

    /// Lists of a Vault not set up that are asked for while its items change and more are
    /// imported open an item once between them for each time it changed. (Fault: a list read
    /// before a change, and ended after a later list, put what it knew in place of what that
    /// one had found, so the next opened the items again.)
    #[test]
    fn lists_asked_for_at_once_open_no_item_twice() {
        const ROUNDS: usize = 24;
        /// Has the lists end once the changes have, or have failed: only then are they waited for.
        struct Ends<'a>(&'a AtomicBool);
        impl Drop for Ends<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let import = || assert!(ask(&eng, &person, VaultPrivateImport { username: Some("sam".into()), ..login(None) }.request(true)).ok, "an item wasn't imported");
        let db = rusqlite::Connection::open(eng.state_dir.join("armada.db")).unwrap();
        db.busy_timeout(HANG_GUARD).unwrap();
        (0..ROUNDS).for_each(|_| import());
        // Each item as it was imported, and as it was after each change.
        let mut kept = ROUNDS;
        let (done, lists) = (AtomicBool::new(false), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            let _ends = Ends(&done);
            let list = || {
                while !done.load(Ordering::SeqCst) {
                    eng.build_vault_snapshot("website", false).expect("a list");
                    lists.fetch_add(1, Ordering::SeqCst);
                }
            };
            let readers: Vec<_> = (0..8).map(|_| scope.spawn(list)).collect();
            for round in 0..ROUNDS {
                let changed = db.execute("UPDATE vault_items SET updated_at = updated_at + 1", []).expect("the items change");
                assert_eq!(changed, ROUNDS + round, "items changed");
                import();
                kept += changed + 1;
                // (More lists than there are readers end from here on: one of them began after
                // the change. Lists that ended while it was being made say nothing of it.)
                let before = lists.load(Ordering::SeqCst);
                until("lists that begin after the change", HANG_GUARD.as_secs(), &|| lists.load(Ordering::SeqCst) > before + readers.len() || readers.iter().any(|reader| reader.is_finished()));
                assert!(!readers.iter().any(|reader| reader.is_finished()), "a list failed");
            }
        });
        let names = eng.build_vault_snapshot("website", false).unwrap().items.into_iter().filter(|i| i.username.as_deref() == Some("sam")).count();
        let backend = eng.vault.backend.read().unwrap();
        let Backend::Legacy(crypto) = &*backend else { panic!("the Vault is set up") };
        let opened = crypto.opened.load(Ordering::Relaxed);
        assert_eq!(names, 2 * ROUNDS, "items listed by name");
        assert!(opened <= kept, "{opened} opened, of {kept} there were to look at");
    }

    #[test]
    fn a_legacy_host_warns_that_it_cannot_keep_release_keys_out_of_ssh() {
        let (eng, _dir) = two_projects();
        let person = person("sam");
        let reserve = Request::VaultReserve { tree_id: "website".into(), item_id: "key".into(), role: olo_armada_proto::VaultReleaseRole::Crx };
        let clear = Request::VaultAllowSsh { fingerprint: "SHA256:sample".into() };
        for request in [reserve, clear] {
            let reply = ask(&eng, &person, request);
            assert_eq!(reply.error_code.as_deref(), Some("vault_setup_required"));
            let why = reply.error.unwrap();
            assert!(why.contains("Vault service") && why.contains("release key") && why.contains("SSH"), "{why}");
        }
    }

    #[test]
    fn a_legacy_vault_explains_which_edits_need_the_service() {
        use olo_armada_proto::{VaultKeyUse, VaultOptions};

        let (eng, _dir) = two_projects();
        let person = person("sam");
        for (options, field) in [
            (VaultOptions { key_use: Some(VaultKeyUse::Ssh), ..Default::default() }, "Key Use"),
            (VaultOptions { tags: Some(vec![]), ..Default::default() }, "tags"),
            (VaultOptions { ask_before_signing: Some(false), ..Default::default() }, "Ask Before Signing"),
        ] {
            let reply = ask(&eng, &person, Request::VaultEdit { tree_id: "website".into(), item_ids: vec!["key".into()], options });
            assert_eq!(reply.error_code.as_deref(), Some("vault_setup_required"));
            let why = reply.error.unwrap();
            assert!(why.contains("Vault service") && why.contains(field), "{why}");
        }
    }

    #[test]
    fn an_hour_still_shares_a_password_while_the_vault_service_needs_an_update() {
        use olo_armada_proto::{VaultOptions, VaultSharing};

        let (eng, _dir) = two_projects();
        let _service = Service::start(&eng, false);
        let person = CallerContext::operator();
        let Some(ResponseData::VaultItem(item)) = ask(&eng, &person, login(None).request(false)).data else { panic!() };
        eng.vault.service_update.store(true, Ordering::Release);
        let hour = |ask_before_signing| Request::VaultEdit {
            tree_id: "website".into(), item_ids: vec![item.item_id.clone()],
            options: VaultOptions { sharing: Some(VaultSharing::Hour), ask_before_signing, ..Default::default() },
        };
        assert_eq!(ask(&eng, &person, hour(Some(false))).error_code.as_deref(), Some("vault_update_required"));
        assert!(eng.build_vault_snapshot("website", true).unwrap().items.is_empty());
        let start = now_ms();
        assert!(ask(&eng, &person, hour(None)).ok);
        let snapshot = eng.build_vault_snapshot("website", true).unwrap();
        let VaultShare::Until(end) = snapshot.items[0].share else { panic!() };
        assert!((start..=now_ms()).contains(&(end - 3_600_000)));
    }

    #[test]
    fn an_older_vault_list_cannot_hide_a_second_import() {
        held_vault_list(false);
    }

    #[test]
    fn a_new_vault_setup_can_finish_while_the_previous_service_owes_a_list() {
        held_vault_list(true);
    }

    fn held_vault_list(setup: bool) {
        let (eng, _dir) = two_projects();
        let (held, list) = std::sync::mpsc::channel();
        let _service = Service::with_held_list(&eng, false, Some(held));
        let updates = eng.subscribe_push();
        let first = eng.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let added = ask(&first, &CallerContext::operator(), Request::VaultImportPrivate(login(None))).ok;
            let _ = done.send(added);
        });
        let (mut stream, reply) = list.recv_timeout(HANG_GUARD).expect("the first import listed one item");
        if setup {
            assert!(ask(&eng, &CallerContext::operator(), Request::VaultActivate).ok);
            let deadline = std::time::Instant::now() + HANG_GUARD;
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if let ServerPush::VaultUpdated(snapshot) = updates.recv_timeout(left).expect("the new service to come up")
                    && snapshot.tree_id == "website"
                    && snapshot.storage == VaultStorage::Service
                {
                    assert_eq!(snapshot.items.len(), 1);
                    break;
                }
            }
        } else {
            let second = VaultPrivateImport { title: "Another login".into(), ..login(None) };
            assert!(ask(&eng, &CallerContext::operator(), Request::VaultImportPrivate(second)).ok);
        }
        stream.write_all(&reply).unwrap();
        assert!(finished.recv_timeout(HANG_GUARD).expect("the first import finished"));
        worker.join().unwrap();
        let sizes: Vec<_> = updates
            .try_iter()
            .filter_map(|push| match push {
                ServerPush::VaultUpdated(snapshot) if snapshot.tree_id == "website" => Some(snapshot.items.len()),
                _ => None,
            })
            .collect();
        if setup {
            assert!(sizes.is_empty(), "the previous service sent a list after setup");
        } else {
            assert_eq!(sizes.last(), Some(&2), "the subscriber saw {sizes:?} items");
        }
    }

    // Keep the first completed list at the service boundary. A second
    // connection can import and list another item before this reply arrives.
    struct Buffered(UnixStream, Vec<u8>);

    impl std::io::Read for Buffered {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.0, bytes)
        }
    }

    impl Write for Buffered {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.1.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Service {
        socket: PathBuf,
        clock: Arc<AtomicI64>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Service {
        fn start(eng: &Arc<ArmadaEngine>, miss_first: bool) -> Self {
            Self::with_held_list(eng, miss_first, None)
        }

        fn with_held_list(eng: &Arc<ArmadaEngine>, miss_first: bool, mut hold: Option<std::sync::mpsc::Sender<(UnixStream, Vec<u8>)>>) -> Self {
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
                    } else if hold.is_some() {
                        let mut buffered = Buffered(stream, Vec::new());
                        vault_wire::serve_with_move_limit(&store, &mut buffered, usize::MAX, || time.load(Ordering::Acquire)).unwrap();
                        let Buffered(mut stream, bytes) = buffered;
                        // The first four bytes carry the frame length.
                        if matches!(serde_json::from_slice(&bytes[4..]), Ok(vault_wire::Reply::List(items)) if items.len() == 1 && items[0].tree_id == "website") {
                            hold.take().unwrap().send((stream, bytes)).unwrap();
                        } else {
                            stream.write_all(&bytes).unwrap();
                        }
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
            let _ = std::fs::remove_file(&self.socket);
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
        let mut client = its.daemon();
        client.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let read = RpcEnvelope { id: 72, caller: CallerContext::operator(), request: Request::VaultPending };
        writeln!(client, "{}", serde_json::to_string(&read).unwrap()).unwrap();
        let line = BufReader::new(client).lines().next().unwrap().unwrap();
        let reply: RpcReply = serde_json::from_str(&line).unwrap();
        assert_eq!(reply.id, 72);
        assert!(!reply.ok);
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

    fn release_material() -> [zeroize::Zeroizing<Vec<u8>>; 3] {
        use aws_lc_rs::{
            encoding::{AsDer, Pkcs8V1Der},
            rsa::KeySize,
            signature::{Ed25519KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair, RsaKeyPair},
        };
        use zeroize::Zeroizing;

        let rsa: Pkcs8V1Der<'_> = RsaKeyPair::generate(KeySize::Rsa4096).unwrap().as_der().unwrap();
        let ed = Ed25519KeyPair::generate().unwrap().to_pkcs8v1().unwrap();
        let ml = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).unwrap().to_pkcs8v1().unwrap();
        [rsa.as_ref(), ed.as_ref(), ml.as_ref()].map(|k| Zeroizing::new(k.to_vec()))
    }

    fn release_keys(eng: &Arc<ArmadaEngine>, person: &CallerContext) -> [String; 3] {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use zeroize::Zeroizing;

        release_material().map(|der| {
            let body = Zeroizing::new(STANDARD.encode(&*der));
            let pem = Zeroizing::new(format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", body.as_str()));
            vault_add(eng, person, "website", "Release", vec![vault_field("private_key", &pem)]).unwrap()
        })
    }

    #[test]
    fn only_the_named_run_can_sign_the_granted_release() {
        use aws_lc_rs::signature::{ED25519, ML_DSA_87, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey, VerificationAlgorithm};
        use base64::{Engine as _, engine::general_purpose::{STANDARD, STANDARD_NO_PAD}};
        use olo_armada_proto::VaultReleaseRole::{Crx, Ed25519, MlDsa87};
        use olo_armada_proto::{ReleaseSigning, SigningGrant, release_manifest::MAX_MANIFEST};
        use sha2::{Digest, Sha256};

        let (eng, _dir) = two_projects();
        let service = Service::start(&eng, false);
        let person = person("sam");
        let tree = "website";
        let repo = "sam/site";
        let tag = "v2026.12.12";
        let keys = release_keys(&eng, &person);
        let manifest = serde_json::to_vec_pretty(&serde_json::json!({
            "format": "olo-release-v1", "repo": repo, "tag": tag, "commit": "a".repeat(40), "version": "2026.12.12-aaaaaaaa", "architecture": "x86_64",
            "extension_id": "b".repeat(32), "extension_version": "1.0",
            "files": [{"name":"sample.tar.zst", "size":42, "sha512":"1".repeat(128)}]
        })).unwrap();
        let crx = b"Cr24 test package";
        let other = agent_caller(&eng, "shop", "clerk");
        let sibling = agent_caller(&eng, tree, "b-2");
        for (item, role) in keys.iter().zip([Crx, Ed25519, MlDsa87]) {
            let agent = agent_caller(&eng, tree, "qa");
            let share = |share| ask(&eng, &person, Request::VaultShare { tree_id: tree.into(), item_ids: vec![item.clone()], share });
            let grant = |who: &CallerContext, on: bool| {
                let grant = on.then(|| SigningGrant { handle: "qa".into(), repo: repo.into(), tag: tag.into() });
                ask(&eng, who, Request::VaultSigningGrant { tree_id: tree.into(), item_id: Some(item.clone()), grant })
            };
            let public = || Request::VaultPublicKey { tree_id: tree.into(), item_id: item.clone() };
            assert!(!ask(&eng, &person, public()).ok);
            assert!(share(VaultShare::Off).ok);
            assert!(ask(&eng, &person, Request::VaultReserve { tree_id: tree.into(), item_id: item.clone(), role }).ok);
            assert!(!ask(&eng, &agent, public()).ok);
            let Some(ResponseData::VaultPublicKey { fingerprint, spki, role: found }) = ask(&eng, &person, public()).data else { panic!("public key missing") };
            assert_eq!(found, role);
            let der = STANDARD.decode(spki).unwrap();
            assert_eq!(fingerprint, format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&der))));
            assert!(!grant(&person, true).ok);
            let end = service.clock.load(Ordering::Acquire) + 3_600_000;
            let options = olo_armada_proto::VaultOptions { sharing: Some(olo_armada_proto::VaultSharing::Hour), ..Default::default() };
            assert!(ask(&eng, &person, Request::VaultEdit { tree_id: tree.into(), item_ids: vec![item.clone()], options }).ok);
            let snapshot = eng.build_vault_snapshot(tree, false).unwrap();
            let saved = snapshot.items.iter().find(|i| &i.item_id == item).unwrap();
            assert_eq!(saved.share, VaultShare::Until(end));
            assert_eq!(saved.ask_before_signing, Some(false));
            let signing = ReleaseSigning { role, repo: repo.into(), tag: tag.into(), fingerprint, input: None };
            let use_key = |who: &CallerContext, request: ReleaseSigning| ask(&eng, who, Request::VaultSign { tree_id: tree.into(), item_id: item.clone(), signing: request });
            let sign = |who: &CallerContext, input: &[u8]| use_key(who, ReleaseSigning { input: Some(STANDARD.encode(input)), ..signing.clone() });
            let (message, verifier): (&[u8], &'static dyn VerificationAlgorithm) = match role {
                Crx => (crx, &RSA_PKCS1_2048_8192_SHA256),
                Ed25519 => (&manifest, &ED25519),
                MlDsa87 => (&manifest, &ML_DSA_87),
            };
            let hash = Sha256::digest(message);
            let input = if role == Crx { hash.as_slice() } else { message };
            assert!(!grant(&agent, true).ok);
            assert!(!sign(&agent, input).ok);
            assert!(grant(&person, true).ok);
            assert!(use_key(&agent, signing.clone()).ok);
            assert!(!sign(&person, input).ok);
            assert!(!sign(&other, input).ok);
            assert!(!sign(&sibling, input).ok);
            assert!(!use_key(&agent, ReleaseSigning { fingerprint: "wrong".into(), ..signing.clone() }).ok);
            assert!(!use_key(&agent, ReleaseSigning { repo: "sam/other".into(), ..signing.clone() }).ok);
            assert!(!use_key(&agent, ReleaseSigning { tag: "v2".into(), ..signing.clone() }).ok);
            let wrong = if role == Crx { Ed25519 } else { Crx };
            assert!(!use_key(&agent, ReleaseSigning { role: wrong, ..signing.clone() }).ok);
            assert!(!sign(&agent, b"not a release").ok);
            if role != Crx {
                let mut changed = serde_json::from_slice::<serde_json::Value>(&manifest).unwrap();
                changed["repo"] = "sam/other".into();
                assert!(!sign(&agent, changed.to_string().as_bytes()).ok);
                changed["repo"] = repo.into();
                changed["tag"] = "v2".into();
                assert!(!sign(&agent, changed.to_string().as_bytes()).ok);
                let mut large = manifest.clone();
                large.resize(MAX_MANIFEST + 1, b' ');
                assert!(!sign(&agent, &large).ok);
            }
            let Some(ResponseData::VaultSignature { signature, digest }) = sign(&agent, input).data else { panic!("signature missing") };
            let check = UnparsedPublicKey::new(verifier, &der);
            let bytes = STANDARD.decode(signature).unwrap();
            check.verify(message, &bytes).unwrap();
            assert!(check.verify(b"changed", &bytes).is_err());
            assert_eq!(digest, hash.iter().map(|b| format!("{b:02x}")).collect::<String>());
            eng.endpoints.retire(tree, "qa");
            let next = agent_caller(&eng, tree, "qa");
            assert!(!sign(&next, input).ok, "the grant followed the handle");
            assert!(grant(&person, true).ok);
            assert!(grant(&person, false).ok);
            assert!(!sign(&next, input).ok);
            assert!(grant(&person, true).ok);
            service.clock.store(end, Ordering::Release);
            assert!(!sign(&next, input).ok);
            assert!(share(VaultShare::On).ok);
            assert!(!sign(&next, input).ok, "sharing again revived the grant");
            assert!(ask(&eng, &person, public()).ok, "the reservation ended with the grant");
        }
        // Grant a snapshot of the project. Re-sharing the third key does
        // not add it. Revoking one key leaves the other one in use.
        let agent = agent_caller(&eng, tree, "qa");
        let change = |who: &CallerContext, item_id: Option<String>, on: bool| {
            let grant = on.then(|| SigningGrant { handle: "qa".into(), repo: repo.into(), tag: tag.into() });
            ask(&eng, who, Request::VaultSigningGrant { tree_id: tree.into(), item_id, grant })
        };
        let check = |i: usize| {
            let item_id = keys[i].clone();
            let public = Request::VaultPublicKey { tree_id: tree.into(), item_id: item_id.clone() };
            let Some(ResponseData::VaultPublicKey { fingerprint, role, .. }) = ask(&eng, &person, public).data else { panic!("missing pin") };
            let signing = ReleaseSigning { role, repo: repo.into(), tag: tag.into(), fingerprint, input: None };
            ask(&eng, &agent, Request::VaultSign { tree_id: tree.into(), item_id, signing }).ok
        };
        let share_last = |share| ask(&eng, &person, Request::VaultShare { tree_id: tree.into(), item_ids: vec![keys[2].clone()], share });
        assert!(share_last(VaultShare::Off).ok);
        assert!(!change(&agent, None, true).ok);
        let Some(ResponseData::VaultSigningGrants(granted)) = change(&person, None, true).data else { panic!("grant failed") };
        assert_eq!(granted.len(), 2);
        for (item_id, role) in keys.iter().zip([Crx, Ed25519]) {
            let public = Request::VaultPublicKey { tree_id: tree.into(), item_id: item_id.clone() };
            let Some(ResponseData::VaultPublicKey { fingerprint, .. }) = ask(&eng, &person, public).data else { panic!("missing pin") };
            assert!(granted.iter().any(|k| &k.item_id == item_id && k.role == role && k.fingerprint == fingerprint));
        }
        assert!(share_last(VaultShare::On).ok);
        assert!(!change(&agent, None, false).ok);
        assert!(check(0) && check(1) && !check(2));
        assert!(change(&person, Some(keys[0].clone()), false).ok);
        assert!(!check(0) && check(1));
        assert!(change(&person, None, false).ok);
        assert!(!check(1));
        assert!(change(&person, None, true).ok);
        assert!(check(2));
        let replace = SigningGrant { handle: "b-2".into(), repo: repo.into(), tag: tag.into() };
        assert!(ask(&eng, &person, Request::VaultSigningGrant { tree_id: tree.into(), item_id: Some(keys[1].clone()), grant: Some(replace) }).ok);
        assert!(!check(1) && check(2));
        drop(service);
        let _restarted = Service::start(&eng, false);
        assert!(!check(2));
        let records = eng.db.audit_details("release_signed");
        assert_eq!(records.len(), 3);
        let notices = eng.db.list_events_since(tree, 0, &[EventKind::DaemonNotice], 100).unwrap();
        let audit = rusqlite::Connection::open(eng.state_dir.join("service/vault.db")).unwrap();
        for record in records {
            assert_eq!(record["actor"], "qa");
            assert_eq!(record["granted_by"], "sam");
            let event = notices.iter().find(|e| e.payload == record).unwrap();
            assert!(olo_armada_proto::activity::activity_of(event.kind, Some("qa"), &record).is_some());
            let raw: String = audit.query_row("SELECT field FROM audit WHERE operation = 'release_signed' AND reported_actor = 'qa' AND item = ?1", [record["item_id"].as_str().unwrap()], |r| r.get(0)).unwrap();
            let kept: serde_json::Value = serde_json::from_str(&raw).unwrap();
            for field in ["role", "sha256", "grant"] {
                assert_eq!(kept[field], record[field]);
            }
            for text in [raw, record.to_string(), event.summary.clone()] {
                assert!(!text.contains("PRIVATE KEY") && !text.contains("sample.tar.zst"));
            }
        }
    }

    #[test]
    fn a_signature_needs_its_own_decision_on_the_current_grant() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use olo_armada_proto::{ReleaseSigning, SigningGrant, VaultKeyUse, VaultOptions, VaultReleaseRole::Crx, VaultSharing};

        let (eng, _dir) = two_projects();
        let service = Service::start(&eng, false);
        let person = person("sam");
        let agent = agent_caller(&eng, "website", "qa");
        let tree = "website";
        let policy = VaultOptions { key_use: Some(VaultKeyUse::Signing(Crx)), ..Default::default() };
        let invalid = Request::VaultPut { item: login(None), options: policy.clone() };
        assert!(!ask(&eng, &person, invalid).ok);
        assert!(eng.build_vault_snapshot(tree, false).unwrap().items.is_empty(), "a failed reservation left an item behind");
        let key = release_keys(&eng, &person)[0].clone();
        let edit = |options| Request::VaultEdit { tree_id: tree.into(), item_ids: vec![key.clone()], options };
        let summary = || eng.build_vault_snapshot(tree, false).unwrap().items.into_iter().find(|i| i.item_id == key).unwrap();
        let tags = vec!["signing".to_owned(), "build".to_owned()];
        let label = edit(VaultOptions { tags: Some(tags.clone()), ..Default::default() });
        assert!(!ask(&eng, &agent, label.clone()).ok);
        assert!(ask(&eng, &person, label).ok);
        assert_eq!(summary().key_use, Some(VaultKeyUse::Ssh));
        assert!(!ask(&eng, &person, edit(policy.clone())).ok, "still shared");
        assert!(ask(&eng, &person, edit(VaultOptions { sharing: Some(VaultSharing::Off), ..policy })).ok);
        assert!(ask(&eng, &person, edit(VaultOptions { sharing: Some(VaultSharing::On), ..Default::default() })).ok);
        assert_eq!(summary().ask_before_signing, Some(true));
        assert_eq!(summary().tags, tags);
        let public = Request::VaultPublicKey { tree_id: tree.into(), item_id: key.clone() };
        let Some(ResponseData::VaultPublicKey { fingerprint, .. }) = ask(&eng, &person, public).data else { panic!() };
        let grant = || Request::VaultSigningGrant {
            tree_id: tree.into(), item_id: Some(key.clone()),
            grant: Some(SigningGrant { handle: "qa".into(), repo: "sam/site".into(), tag: "v1".into() }),
        };
        assert!(ask(&eng, &person, grant()).ok);
        let sign = |input| Request::VaultSign {
            tree_id: tree.into(), item_id: key.clone(),
            signing: ReleaseSigning { role: Crx, repo: "sam/site".into(), tag: "v1".into(), fingerprint: fingerprint.clone(), input },
        };
        assert!(ask(&eng, &agent, sign(None)).ok);
        assert!(!ask(&eng, &agent, sign(Some(STANDARD.encode([0; 31])))).ok);
        assert!(eng.build_vault_snapshot(tree, false).unwrap().signing_questions.is_empty());

        for action in ["deny", "approve", "grant again", "disconnect", "expire"] {
            let pushes = eng.subscribe_push();
            let (reader, peer) = UnixStream::pair().unwrap();
            let caller = CallerContext { asker: Some(olo_armada_proto::Asker(Arc::new(reader.into()))), ..agent.clone() };
            let engine = eng.clone();
            let req = sign(Some(STANDARD.encode([1; 32])));
            let (send, done) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || send.send(ask(&engine, &caller, req)).unwrap());
            let q = loop {
                if let ServerPush::VaultUpdated(snapshot) = pushes.recv_timeout(HANG_GUARD).unwrap()
                    && let Some(q) = snapshot.signing_questions.into_iter().next()
                {
                    break q;
                }
            };
            assert_eq!(q.item_id, key);
            assert_eq!(q.digest, "01".repeat(32));
            assert_eq!(q.fingerprint, fingerprint);
            assert!(eng.build_vault_snapshot(tree, true).unwrap().signing_questions.is_empty());
            let Some(ResponseData::VaultPending { now_ms: host_now, questions: pending }) = ask(&eng, &person, Request::VaultPending).data else { panic!() };
            assert_eq!(pending, [(tree.to_owned(), q.clone())]);
            assert!(host_now >= q.requested_at);
            assert!(eng.vault.questions.visible(|project| project == "shop").is_empty());
            let answer = |tree: &str| Request::VaultAnswer { tree_id: tree.into(), question_id: q.id.clone(), allow: action != "deny" };
            assert!(!ask(&eng, &person, answer("shop")).ok);
            assert!(!ask(&eng, &agent, answer(tree)).ok);
            assert!(!ask(&eng, &agent, sign(Some(STANDARD.encode([2; 32])))).ok);
            match action {
                "grant again" => assert!(ask(&eng, &person, grant()).ok),
                "disconnect" => drop(peer),
                _ => {
                    if action == "expire" {
                        service.clock.store(q.expires, Ordering::Release);
                    }
                    assert!(ask(&eng, &person, answer(tree)).ok);
                }
            }
            let reply = done.recv_timeout(HANG_GUARD).unwrap();
            worker.join().unwrap();
            assert_eq!(reply.ok, action == "approve", "{action}");
            assert!(!ask(&eng, &person, answer(tree)).ok, "replayed answer");
            assert!(eng.build_vault_snapshot(tree, false).unwrap().signing_questions.is_empty());
        }
        let signed = eng.db.audit_details("release_signed");
        assert_eq!(signed.len(), 1);
        assert_eq!(signed[0]["approved_by"], "sam");
        let db = rusqlite::Connection::open(eng.state_dir.join("service/vault.db")).unwrap();
        for (event, n) in [("signing_requested", 5), ("signing_approved", 1), ("signing_denied", 1), ("signing_cancelled", 3)] {
            assert_eq!(db.query_row("SELECT COUNT(*) FROM audit WHERE operation = ?1", [event], |r| r.get::<_, i64>(0)).unwrap(), n);
        }
    }

    #[test]
    fn release_keys_stop_signing_for_ssh_even_on_an_open_agent_connection() {
        use crate::agent_keys::{FAILURE, REQUEST_IDENTITIES, SIGN_REQUEST, SIGN_RESPONSE, listed, put};
        use aws_lc_rs::signature::Ed25519KeyPair;
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use olo_armada_proto::VaultReleaseRole::{Crx, Ed25519, MlDsa87};
        use zeroize::Zeroizing;

        let (eng, _dir) = two_projects();
        let person = person("sam");
        let service = Service::start(&eng, false);
        let add = |tree: &str, title: &str, der: &[u8]| {
            let body = Zeroizing::new(STANDARD.encode(der));
            let pem = Zeroizing::new(format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", body.as_str()));
            vault_add(&eng, &person, tree, title, vec![vault_field("private_key", &pem)]).unwrap()
        };
        let [rsa, ed, ml] = release_material();
        let crx = add("website", "Extension", rsa.as_ref());
        let release = add("website", "Release", ed.as_ref());
        let pq = add("website", "Release PQ", ml.as_ref());
        let deploy = add("website", "Deploy", Ed25519KeyPair::generate().unwrap().to_pkcs8v1().unwrap().as_ref());
        let mut ssh = ssh_agent_of(&eng, "website", "qa");
        let cached = listed(&ssh(&[REQUEST_IDENTITIES])).unwrap();
        assert_eq!(cached.len(), 3);
        let request = |title: &str, flags: u32| {
            let mut msg = vec![SIGN_REQUEST];
            put(&mut msg, &cached.iter().find(|(_, name)| name == title).unwrap().0);
            put(&mut msg, b"session");
            msg.extend_from_slice(&flags.to_be_bytes());
            msg
        };
        let share = |share| {
            let item_ids = vec![crx.clone(), release.clone(), pq.clone()];
            assert!(ask(&eng, &person, Request::VaultShare { tree_id: "website".into(), item_ids, share }).ok);
        };
        let reserve = |item: &str, role| ask(&eng, &person, Request::VaultReserve { tree_id: "website".into(), item_id: item.into(), role });
        assert!(!reserve(&release, Ed25519).ok, "still shared");
        share(VaultShare::Off);
        assert!(!reserve(&release, Crx).ok, "the role must match the key");
        assert!(reserve(&crx, Crx).ok);
        let Some(ResponseData::VaultReserved { ssh_fingerprint: Some(id) }) = reserve(&release, Ed25519).data else { panic!("missing SSH fingerprint") };
        assert!(reserve(&pq, MlDsa87).ok);
        let clear = || Request::VaultAllowSsh { fingerprint: id.clone() };
        assert!(!ask(&eng, &person, clear()).ok, "the item is still reserved");
        let end = service.clock.load(Ordering::Acquire) + 60_000;
        share(VaultShare::Until(end));

        // Do not request a new list before using the old identities.
        assert_eq!(ssh(&request("Release", 0)), vec![FAILURE]);
        assert_eq!(ssh(&request("Extension", olo_ssh_sign::RSA_SHA2_256)), vec![FAILURE]);
        assert_eq!(ssh(&request("Deploy", 0))[0], SIGN_RESPONSE);
        add("website", "Extension copy", rsa.as_ref());
        add("website", "Release copy", ed.as_ref());
        let damaged = add("website", "Damaged copy", ed.as_ref());
        let offered = listed(&ssh(&[REQUEST_IDENTITIES])).unwrap();
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].1, "Deploy");
        drop(ssh);
        drop(service);

        let dir = eng.state_dir.join("service");
        // Reopen the previous service format. Preserve every ciphertext and
        // deadline, including the reservation for a key SSH also accepts.
        let db = rusqlite::Connection::open(dir.join("vault.db")).unwrap();
        let sealed = || db.prepare("SELECT id, sealed FROM items ORDER BY id").unwrap()
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        db.execute("UPDATE items SET sealed = x'00' WHERE id = ?1", [&damaged]).unwrap();
        let before = sealed();
        db.execute_batch("UPDATE items SET summary = json_remove(summary, '$.key_use', '$.ask_before_signing'); PRAGMA user_version=0;").unwrap();
        let store = VaultStore::open(&dir).unwrap();
        assert_eq!(before, sealed());
        let saved = store.list("website", false, end - 1).unwrap();
        let unreadable = saved.iter().find(|k| k.item_id == damaged).unwrap();
        assert_eq!(unreadable.key_use, None);
        assert_eq!(db.query_row("SELECT count(*) FROM audit WHERE operation = 'key_use_unreadable' AND item = ?1", [&damaged], |r| r.get::<_, i64>(0)).unwrap(), 1);
        let key = saved.iter().find(|k| k.item_id == release).unwrap();
        assert_eq!(key.key_use, Some(olo_armada_proto::VaultKeyUse::Signing(Ed25519)));
        assert_eq!(key.share, VaultShare::Until(end));
        assert_eq!(key.ask_before_signing, Some(true));
        assert_eq!(store.expire(end).unwrap().0.len(), 3);
        let reserved = [crx, release, pq];
        store.share_many("website", &reserved, VaultShare::On, "Sam", end).unwrap();
        let keys = store.ssh_keys("website", end).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].2, deploy);
        let access = crate::vault_store::VaultAccess { reported_actor: "sam".into(), agent: false };
        let options = olo_armada_proto::VaultOptions {
            key_use: Some(olo_armada_proto::VaultKeyUse::Inactive), sharing: Some(olo_armada_proto::VaultSharing::Off), ..Default::default()
        };
        store.edit("website", &reserved[1..2], &options, &access, end).unwrap();
        assert_eq!(store.ssh_keys("website", end).unwrap(), keys, "changing Key Use exposed the copy");
        store.remove_many("website", &reserved, None).unwrap();
        assert_eq!(store.ssh_keys("website", end).unwrap(), keys, "removing a release item made a copy available to SSH");
        drop(store);
        let _restarted = Service::start(&eng, false);
        add("shop", "Another copy", ed.as_ref());
        let mut other = ssh_agent_of(&eng, "shop", "clerk");
        assert!(listed(&other(&[REQUEST_IDENTITIES])).unwrap().is_empty());
        assert_eq!(ask(&eng, &agent_caller(&eng, "shop", "clerk"), clear()).error_code.as_deref(), Some("forbidden"));
        assert!(ask(&eng, &person, clear()).ok);
        assert_eq!(listed(&other(&[REQUEST_IDENTITIES])).unwrap().len(), 1);
        let audit = rusqlite::Connection::open(dir.join("vault.db")).unwrap();
        let who: String = audit.query_row("SELECT reported_actor FROM audit WHERE operation = 'release_ssh_allowed' AND field = ?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(who, "sam");
        let denied: i64 = audit.query_row("SELECT COUNT(DISTINCT item) FROM audit WHERE operation = 'ssh_sign_refused' AND reported_actor = 'qa'", [], |r| r.get(0)).unwrap();
        assert_eq!(denied, 2);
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

    /// An item imported whole, as `oa vault import` and the app send it: every field (an
    /// empty one too) in its section, each website, and attachments in parts, one larger
    /// than a part. (Faults: empty fields, sections, all but the first website and every
    /// attachment were dropped; an attachment's last bytes, a NUL and newlines, lost; a
    /// read of the outline counted as a read of the secrets; a host that can't keep an
    /// attachment keeping the item without it.)
    #[test]
    fn an_item_imported_whole_keeps_sections_websites_and_attachments_byte_for_byte() {
        use olo_armada_proto::op_cli::{ImportedOpItem, OpFile, whole_import};
        use olo_armada_proto::{VAULT_FILE_PART, VaultFieldPayload, VaultFileData, VaultFileRef};
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let qa = agent_caller(&eng, "website", "qa");
        let mut big = vec![7u8; VAULT_FILE_PART];
        big.extend_from_slice(b"\0\n\n");
        let contents = [zeroize::Zeroizing::new(big.clone()), zeroize::Zeroizing::new(Vec::new())];
        let file = |name: &str, size: usize, section: Option<&str>| OpFile { name: name.into(), size: Some(size as u64), section: section.map(str::to_owned), reference: String::new() };
        let field = |key: &str, value: &str, secret, section: Option<&str>, kind: &str| VaultFieldPayload {
            key: key.into(),
            label: key.replace('_', " "),
            value: value.into(),
            secret,
            section: section.map(str::to_owned),
            kind: Some(kind.into()),
        };
        let item = || ImportedOpItem {
            tags: Vec::new(),
            title: "Stripe".into(),
            category: "LOGIN".into(),
            url: Some("https://b.example".into()),
            username: Some("qa@example.com".into()),
            source_op_ref: "op://Work/Stripe".into(),
            fields: vec![
                field("username", "qa@example.com", false, None, "string"),
                field("password", "fixture", true, None, "concealed"),
                field("recovery_code", "", true, Some("Production"), "concealed"),
                field("website", "https://a.example", false, None, "website"),
                field("website_2", "https://b.example", false, None, "website"),
            ],
            files: vec![file("cert.der", contents[0].len(), Some("Certificates")), file("empty.txt", 0, None)],
        };
        let import = |caller: &CallerContext, item: ImportedOpItem, contents: &[zeroize::Zeroizing<Vec<u8>>]| {
            let mut last = None;
            for request in whole_import("website", item, contents, true, None) {
                last = Some(ask(&eng, caller, request));
                if !last.as_ref().unwrap().ok {
                    break;
                }
            }
            last.unwrap()
        };
        let listed = || eng.build_vault_snapshot("website", false).unwrap().items.len();
        let keeps = || {
            let snapshot = eng.build_vault_snapshot("website", false).unwrap();
            (snapshot.keeps_sections, snapshot.keeps_whole_items)
        };
        assert_eq!(keeps(), (true, false), "a legacy Vault says it keeps sections, and no attachment");

        // The legacy Vault keeps sections but no attachment: the item is refused whole.
        let refused = import(&person, item(), &contents);
        assert_eq!(refused.error_code.as_deref(), Some("vault_setup_required"), "{:?}", refused.error);
        assert_eq!(listed(), 0);

        let _service = Service::start(&eng, false);
        assert_eq!(keeps(), (true, true), "a current Vault service says it keeps items whole");
        let Some(ResponseData::VaultItem(added)) = import(&person, item(), &contents).data else { panic!("whole import failed") };
        let ask_outline = Request::VaultOutline { tree_id: "website".into(), item_id: added.item_id.clone() };
        let Some(ResponseData::VaultOutline(outline)) = ask(&eng, &qa, ask_outline.clone()).data else { panic!("outline failed") };
        let fields: Vec<_> = outline.fields.iter().map(|f| (f.key.as_str(), f.empty, f.section.as_deref(), f.kind.as_deref(), f.value.as_deref())).collect();
        assert_eq!(
            fields,
            [
                ("username", false, None, Some("string"), Some("qa@example.com")),
                ("password", false, None, Some("concealed"), None),
                ("recovery_code", true, Some("Production"), Some("concealed"), None),
                ("website", false, None, Some("website"), Some("https://a.example")),
                ("website_2", false, None, Some("website"), Some("https://b.example")),
            ]
        );
        let files: Vec<_> = outline.files.iter().map(|f| (f.name.as_str(), f.size, f.section.as_deref())).collect();
        assert_eq!(files, [("cert.der", big.len() as u64, Some("Certificates")), ("empty.txt", 0, None)]);

        // An agent reads an attachment in parts, by its name, then by its id.
        let read_of = |item: &str, file: VaultFileRef, offset| ask(&eng, &qa, Request::VaultReadFile { tree_id: "website".into(), item_id: item.into(), file, offset });
        let read = |name: &str, offset| read_of(&added.item_id, VaultFileRef::Named(name.into()), offset);
        let mut got = Vec::new();
        let mut name = "cert.der".to_owned();
        while got.len() < big.len() {
            let Some(ResponseData::VaultFile(part)) = read(&name, got.len() as u64).data else { panic!("read failed at {}", got.len()) };
            got.extend_from_slice(&part.data.decode().unwrap());
            name = part.file.id;
        }
        assert_eq!(got, big);
        assert!(matches!(read("empty.txt", 0).data, Some(ResponseData::VaultFile(part)) if part.data.decode().unwrap().is_empty()));
        assert_eq!(read("missing.txt", 0).error_code.as_deref(), Some("vault_file_missing"));
        let audit = rusqlite::Connection::open(eng.state_dir.join("service/vault.db")).unwrap();
        let operations: Vec<String> = audit.prepare("SELECT operation FROM audit ORDER BY seq").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(operations, ["read_file", "read_file"], "the outline read a secret, or each part was logged");

        // Asked for by its ID, an attachment is that one or none: not another item's, whose ID
        // one here has for its name. (Fault: the app's Save…, which asks by ID, saved the one
        // of that name.)
        let other = outline.files[0].id.clone();
        let named = ImportedOpItem { files: vec![file(&other, 0, None)], ..item() };
        let Some(ResponseData::VaultItem(second)) = import(&person, named, &contents[1..]).data else { panic!("whole import failed") };
        assert_eq!(read_of(&second.item_id, VaultFileRef::Id(other.clone()), 0).error_code.as_deref(), Some("vault_file_missing"));
        assert!(read_of(&second.item_id, VaultFileRef::Named(other), 0).ok, "nor by its name");
        assert!(ask(&eng, &person, Request::VaultRemove { tree_id: "website".into(), item_id: second.item_id }).ok);

        // Unshared, the agent can neither outline it nor read an attachment.
        assert!(ask(&eng, &person, Request::VaultShare { tree_id: "website".into(), item_ids: vec![added.item_id.clone()], share: VaultShare::Off }).ok);
        assert_eq!(ask(&eng, &qa, ask_outline).error_code.as_deref(), Some("vault_unshared"));
        assert_eq!(read("cert.der", 0).error_code.as_deref(), Some("vault_unshared"));

        // Parts out of order, an attachment over 8 MB, and an import that names an upload
        // that never all came are refused; nothing is added.
        let part = |upload: &str, index, last, len| ask(&eng, &person, Request::VaultFilePart { upload: upload.into(), index, last, data: VaultFileData::encode(&vec![1; len]) });
        assert_eq!(part("late", 1, true, 1).error_code.as_deref(), Some("invalid_request"));
        for index in 0..4 {
            assert!(part("huge", index, false, VAULT_FILE_PART).ok);
        }
        assert_eq!(part("huge", 4, true, 1).error_code.as_deref(), Some("vault_file_too_large"));
        assert!(part("open", 0, false, 1).ok);
        let unfinished =
            Request::VaultImportWhole { item: login(None), shared: true, options: None, files: vec![olo_armada_proto::VaultFileUpload { upload: "open".into(), name: "a.txt".into(), section: None }] };
        assert_eq!(ask(&eng, &person, unfinished).error_code.as_deref(), Some("vault_upload_missing"));
        assert_eq!(listed(), 1);

        // A service from the previous build would drop the attachments: refused till it's updated.
        eng.vault.service_update.store(true, Ordering::Release);
        assert_eq!(import(&person, item(), &contents).error_code.as_deref(), Some("vault_update_required"));
        assert_eq!(listed(), 1);
    }

    fn upload(eng: &Arc<ArmadaEngine>, upload: &str, index: u32, last: bool, len: usize) -> Option<String> {
        let data = olo_armada_proto::VaultFileData::encode(&vec![1; len]);
        ask(eng, &CallerContext::operator(), Request::VaultFilePart { upload: upload.into(), index, last, data }).error_code
    }

    /// An import refused while the Vault service waits for its update lets go of the
    /// attachments sent for it, one that sets tags too, and none is taken in till then.
    /// (Fault: an import with tags left them held, up to 64 MB for five minutes, and the
    /// next import was told the Vault was busy.)
    #[test]
    fn an_import_refused_during_an_update_keeps_none_of_its_attachments() {
        let (eng, _dir) = two_projects();
        let person = CallerContext::operator();
        let _service = Service::start(&eng, false);
        let import = |options: Option<olo_armada_proto::VaultOptions>| {
            let files = vec![olo_armada_proto::VaultFileUpload { upload: "u".into(), name: "a.txt".into(), section: None }];
            ask(&eng, &person, Request::VaultImportWhole { item: login(None), shared: false, options, files }).error_code
        };
        assert_eq!(upload(&eng, "u", 0, true, 1), None);
        eng.vault.service_update.store(true, Ordering::Release);
        let tagged = olo_armada_proto::VaultOptions { tags: Some(vec!["work".into()]), ..Default::default() };
        assert_eq!(import(Some(tagged)).as_deref(), Some("vault_update_required"));
        assert_eq!(upload(&eng, "v", 0, true, 1).as_deref(), Some("vault_update_required"), "an attachment was taken in for an import that would be refused");
        eng.vault.service_update.store(false, Ordering::Release);
        assert_eq!(import(None).as_deref(), Some("vault_upload_missing"), "the refused import's attachment is still held");
    }

    /// An import its sender ends gives back the room its attachments took. (Fault: stopped
    /// or failed part way, its attachments stayed held for five minutes, and the next import
    /// was told the Vault was busy.)
    #[test]
    fn attachments_let_go_of_by_their_sender_give_their_room_back() {
        use olo_armada_proto::VAULT_FILE_PART;
        let (eng, _dir) = two_projects();
        let _service = Service::start(&eng, false);
        let ids: Vec<String> = (0..8).map(|n| format!("u{n}")).collect();
        for id in &ids {
            for index in 0..4 {
                assert_eq!(upload(&eng, id, index, index == 3, VAULT_FILE_PART), None);
            }
        }
        assert_eq!(upload(&eng, "next", 0, true, 1).as_deref(), Some("vault_busy"));
        assert!(ask(&eng, &person("sam"), Request::VaultUploadsDrop { uploads: ids.clone() }).ok);
        assert_eq!(upload(&eng, "next", 0, true, 1).as_deref(), Some("vault_busy"), "one person's attachments were let go of by another");
        assert!(ask(&eng, &CallerContext::operator(), Request::VaultUploadsDrop { uploads: ids }).ok);
        assert_eq!(upload(&eng, "next", 0, true, 1), None);
    }
}
