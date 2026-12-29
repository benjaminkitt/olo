//! Exercise real creator methods on disposable files in the test namespace.
use super::*;

const BROWSER: &str = "com.superlogical.fs.browser";
const VIEWER: &str = "com.superlogical.viewer.file";

async fn start(version: &str) -> Result<Scratch> {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    Ok(Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?)
}

async fn pinned(server: &Scratch, version: &str, revision: u32) -> Result<ControlClient> {
    let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert_eq!(ctrl.api_revision(), revision);
    assert_eq!(ctrl.server_version().await?.payload.version, version);
    Ok(ctrl)
}

async fn call(ctrl: &ControlClient, sid: &str, bid: &str, method: &str, args: Option<Value>) -> Result<Value> {
    let result = ctrl.call_block::<Value>(method, sid, bid, args).await;
    if let Err(ref err) = result {
        eprintln!("Failed {method} at {}: {err}", ctrl.api_revision());
    }
    Ok(result?.payload)
}

#[tokio::test]
#[ignore = "needs the pinned private servers, no SSH client or local agent"]
async fn private_listener_at_29_is_unique_and_closes_with_its_block() -> Result {
    for (version, _) in PINNED_BUILDS {
        let server = start(version).await?;
        let first = pinned(&server, version, 28).await?;
        let owner = pinned(&server, version, 29).await?;
        let (session, _, pane) = server.session(&owner, "Isolated listener").await?;
        owner.session_attach(&session).await?;
        first.session_attach(&session).await?;
        let initial = owner.terminal_process(&session, &pane).await?.payload.child.ok_or("missing shell")?.pid;
        let flavor = "com.superlogical.tunnel.listen";
        let option = || Some(json!({"ssh_agent":true}));
        let early = first.session_new_block(&session, flavor, option(), None).await;
        assert!(matches!(early, Err(RexError::UnsupportedRevision { selected: 28, required: 29, .. })));
        // No connection is made to the listener. Check only its lifetime
        // and the owner-visible block metadata inside this fixture.
        let create = owner.session_new_block(&session, flavor, option(), None).await?.payload;
        let id = create["block_id"].as_str().ok_or("missing listener block")?;
        let info = owner.tunnel_info(&session, id).await?.payload;
        assert!(info.ssh_agent && info.address.as_ref().is_some_and(|address| !address.is_empty()));
        assert_eq!(info.connections, 0);
        assert!(matches!(owner.session_new_block(&session, flavor, option(), None).await, Err(RexError::Api(_))));
        let check = owner.tunnel_info(&session, id).await?.payload;
        assert!(check.ssh_agent && check.address == info.address && check.connections == 0);
        owner.block_close(&session, id).await?;
        assert!(owner.session_list_blocks(&session).await?.payload.blocks.iter().all(|b| b.block_id.as_deref() != Some(id)));
        let next = owner.session_new_block(&session, flavor, option(), None).await?.payload;
        let new_id = next["block_id"].as_str().ok_or("missing new listener")?;
        assert!(new_id != id);
        assert_eq!(owner.tunnel_info(&session, new_id).await?.payload.connections, 0);
        owner.block_close(&session, new_id).await?;
        assert_eq!(owner.terminal_process(&session, &pane).await?.payload.child.ok_or("shell exited")?.pid, initial);
        owner.session_destroy(&session).await?;
        eprintln!("PASS {version} refused API 28, opened and replaced one listener at 29 with no connections");
    }
    Ok(())
}

// Browser and viewer methods become available once their UI is running.
// Keep the real terminal data connection open throughout the interaction.
async fn attach_ui(server: &Scratch, ctrl: &ControlClient, sid: &str, bid: &str) -> Result<TerminalDataStream<tokio::net::UnixStream>> {
    let ticket = ctrl.data_connect(sid, bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
    let socket = tokio::net::UnixStream::connect(&server.sock).await?;
    let mut stream = TerminalDataStream::connect_hello(socket, "localhost", &ticket).await?;
    let mut magic = Vec::new();
    while magic.len() < 8 {
        let TerminalStreamFrame::Bytes(chunk) = stream.next_frame().await? else { return Err("Provider UI ended before the snapshot".into()) };
        magic.extend_from_slice(&chunk[..chunk.len().min(8 - magic.len())]);
    }
    assert!(magic == b"GHOSTSNP");
    // The server can send a blank grid before the creator's first frame.
    // Wait for a read-only method to answer before sending any input.
    let view = ctrl.session_view(sid).await?.payload;
    let (_, _, info) = view.find_block(bid).ok_or("Provider left the session")?;
    let method = match info.flavor.as_str() {
        BROWSER => "com.superlogical.fs.shortcuts",
        VIEWER => "com.superlogical.viewer.shortcuts",
        _ => return Err("Unknown fixture provider".into()),
    };
    timeout(Duration::from_secs(5), async {
        loop {
            match ctrl.call_block::<Value>(method, sid, bid, None).await {
                Ok(_) => break Ok::<(), RexError>(()),
                Err(RexError::Api(e)) if e.status == 409 && e.code == "conflict" && e.message.ends_with("the block's user interface is not running") => {
                    sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .map_err(|_| format!("{method} never became ready at {}", ctrl.api_revision()))??;
    eprintln!("Ready {method} at {}", ctrl.api_revision());
    Ok(stream)
}

async fn browser(server: &Scratch, ctrl: &ControlClient) -> Result<(String, String, Vec<OpenItem>)> {
    let folder = server.dir.join("home/Reading");
    fs::create_dir(&folder)?;
    let mut items = Vec::new();
    for name in ["A note.txt", "Z [2].txt"] {
        let path = folder.join(name);
        fs::write(&path, name.as_bytes())?;
        items.push(OpenItem { kind: "file".into(), name: name.into(), path: path.to_str().unwrap().into(), mime: Some("text/plain".into()), ..Default::default() });
    }
    let (sid, _, _) = server.session(ctrl, "Documents").await?;
    ctrl.session_attach(&sid).await?;
    let layout = json!({"block":{"flavor":BROWSER,"options":{"working_dir":folder}}});
    let created = ctrl.call_raw("session.new_window", Some(json!({"session_id":sid,"layout":layout,"focus":true}))).await?.payload;
    let bid = created["block_ids"][0].as_str().ok_or("Missing file browser")?.to_owned();
    ctrl.session_own_block(&sid, &bid).await?;
    let view = ctrl.session_view(&sid).await?.payload;
    let (_, _, info) = view.find_block(&bid).ok_or("Missing browser in session")?;
    assert_eq!(info.flavor, BROWSER);
    assert_eq!(ctrl.capabilities().preferred_ui(info, &["terminal"]).as_deref(), Some("terminal"));
    assert!(!ctrl.capabilities().supports_block(info, "com.superlogical.terminal.write"));
    Ok((sid, bid, items))
}

#[tokio::test]
#[ignore = "needs the pinned private servers, reads only the creator catalogs"]
async fn the_selected_revision_and_catalog_choose_the_audio_format() -> Result {
    use olo_rex_client::data::{MICROPHONE, SPEAKER, SPEAKER_40};
    const INPUT: &str = "com.superlogical.audio.microphone";
    const OUTPUT: &str = "com.superlogical.audio.speaker";
    for (version, maximum) in PINNED_BUILDS {
        let server = start(version).await?;
        for (revision, speaker) in [(31, None), (39, None), (40, Some(SPEAKER_40)), (41, Some(SPEAKER))] {
            if revision > maximum {
                continue;
            }
            let ctrl = pinned(&server, version, revision).await?;
            assert!(ctrl.audio_protocol(INPUT).is_none() && ctrl.audio_protocol(OUTPUT).is_none());
            ctrl.block_creator_list().await?;
            assert_eq!(ctrl.audio_protocol(OUTPUT), speaker, "{version} API {revision}");
            assert_eq!(ctrl.audio_protocol(INPUT), speaker.map(|_| MICROPHONE), "{version} API {revision}");
            assert!(ctrl.session_list().await?.payload.is_empty());
            eprintln!("PASS {version} API {revision} audio formats matched without opening a stream");
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "read only the private preview and snapshot catalogs, with pairing and routing off"]
async fn advertised_capabilities_do_not_enable_devices_or_host_routes() -> Result {
    use olo_rex_client::data::{MICROPHONE, SPEAKER};
    const ADMIT: &str = "server.pairing.admit";
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 69 {
            continue;
        }
        let server = start(version).await?;
        for revision in [68, 69, 75].into_iter().filter(|&rev| rev <= maximum) {
            let ctrl = pinned(&server, version, revision).await?;
            let help = ctrl.call_raw("help.all", None).await?.payload;
            let methods = help["methods"].as_array().ok_or("Missing API list")?;
            let method = |key: &str| methods.iter().find(|item| item["name"] == key);
            let guest = revision >= 69;
            assert_eq!(ctrl.supports(ADMIT), guest);
            assert_eq!(method(ADMIT).is_some(), guest);
            if let Some(admit) = method(ADMIT) {
                for field in ["device_id", "session_id", "block_id"] {
                    assert!(admit["input_schema"]["properties"].get(field).is_some());
                }
            }
            let create = method("session.new_block").ok_or("Missing hosted block contract")?;
            assert!(create["input_schema"]["properties"].get("host").is_some());
            let status = method("server.status").ok_or("Missing server status")?;
            let fields = &status["output_schema"]["properties"];
            assert!(fields["tailscale"]["properties"].get("outbound").is_some());
            assert!(fields["pairing"]["properties"].get("devices").is_some());
            if guest {
                assert!(fields["pairing"]["properties"].get("guests").is_some());
            }
            let creators = ctrl.block_creator_list().await?.payload;
            for flavor in [BROWSER, VIEWER] {
                assert!(creators.creators.iter().any(|c| c.availability.as_ref().is_none_or(|a| a.is_ready())
                    && c.flavors.iter().any(|f| f.flavor == flavor)));
            }
            assert_eq!(ctrl.audio_protocol("com.superlogical.audio.microphone"), Some(MICROPHONE));
            assert_eq!(ctrl.audio_protocol("com.superlogical.audio.speaker"), Some(SPEAKER));
            let status = ctrl.server_status().await?.payload;
            let pairing = status.pairing.ok_or("Missing pairing state")?;
            assert!(pairing.state == "off" && pairing.open_until.is_none() && pairing.request.is_none());
            assert!(pairing.devices.is_empty() && pairing.guests.is_empty());
            let network = status.tailscale.ok_or("Missing tailnet state")?;
            assert!(network.state == "disabled" && network.outbound != Some(true));
            assert!(ctrl.hosts_list().await?.payload.hosts.is_empty());
            assert!(ctrl.session_list().await?.payload.is_empty());
            eprintln!("PASS {version} API {revision} guest method={guest}, paired and routed devices off, media formats read only");
        }
    }
    Ok(())
}

async fn select_last(ctrl: &ControlClient, sid: &str, browser: &str, wanted: &OpenItem) -> Result {
    // Directory enumeration can finish after session.new_window returns.
    timeout(Duration::from_secs(5), async {
        loop {
            call(ctrl, sid, browser, "com.superlogical.fs.select_last", None).await?;
            let selection = call(ctrl, sid, browser, "com.superlogical.fs.selected", None).await?;
            if selection["items"][0]["name"].as_str() == Some(wanted.name.as_str()) {
                assert!(selection["items"][0]["path"].as_str() == Some(wanted.path.as_str()));
                assert_eq!(selection["items"][0]["kind"], "file");
                return Ok::<(), Box<dyn std::error::Error>>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

// The snapshot documents client.action with missing rename arguments as
// a block-initiated prompt. Only disposable files in the guest are involved.
#[tokio::test]
#[ignore = "needs the verified private preview and snapshot servers"]
async fn browser_folder_changes_follow_the_selected_api() -> Result {
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 61 {
            continue;
        }
        let server = start(version).await?;
        let owner = pinned(&server, version, maximum).await?;
        owner.block_creator_list().await?;
        let (sid, bid, items) = browser(&server, &owner).await?;
        let _stream = attach_ui(&server, &owner, &sid, &bid).await?;
        select_last(&owner, &sid, &bid, &items[1]).await?;

        let older = pinned(&server, version, 60).await?;
        older.session_attach(&sid).await?;
        let (reader, mut events) = server.connect_with_range(ApiRange::pinned(61)).await?;
        reader.session_bootstrap("all", Some(&sid), None, &[]).await?;
        reader.block_creator_list().await?;
        let report = |client: &ControlClient| {
            let client = client.clone();
            let request = json!({"session_id":sid, "block_id":bid, "method":"pwd"});
            async move { client.call::<TerminalPwd>("block.method", Some(request)).await }
        };
        let old_report = match report(&older).await {
            Ok(reply) => reply.payload.pwd.is_some(),
            Err(RexError::Api(_)) => false,
            Err(other) => return Err(other.into()),
        };
        let parent = server.dir.join("home");
        let path_is = |name: &str, folder: &std::path::Path| name.trim_end_matches('/').ends_with(folder.to_str().unwrap());
        let description = reader.session_describe_block(&sid, &bid).await?.payload;
        assert_eq!(description.block.block_id.as_deref(), Some(bid.as_str()));
        assert_eq!(description.block.creator_name, "com.superlogical.fs");
        assert_eq!(description.block.flavor, BROWSER);
        assert!(description.api.as_ref().is_some_and(|api| api.methods.contains_key("pwd")));
        let before = report(&reader).await?.payload.pwd.ok_or("Missing browser folder at API 61")?;
        assert!(path_is(&before, &parent.join("Reading")));
        call(&owner, &sid, &bid, "com.superlogical.fs.go_parent", None).await?;
        let changed = event(&mut events, |ev| {
            matches!(ev,
                ControlEvent::BlockEvent { session_id, block_id, name, payload, .. }
                if session_id == &sid && block_id == &bid && name == "pwd_changed"
                    && payload["pwd"].as_str().is_some_and(|pwd| path_is(pwd, &parent))
            )
        })
        .await?;
        let ControlEvent::BlockEvent { payload, .. } = changed else { unreachable!() };
        let after = report(&reader).await?.payload.pwd.ok_or("Missing new folder")?;
        assert!(path_is(&after, &parent));
        assert!(payload["pwd"].as_str() == Some(after.as_str()));
        assert!(items.iter().all(|item| std::path::Path::new(&item.path).is_file()));
        owner.session_destroy(&sid).await?;
        eprintln!("PASS {version} API 61 browser folder reads and event matched, API60_method={old_report}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs verified snapshot builds in OLO_REX_TEST_BUILDS"]
async fn pinned_browser_rename_prompt_targets_its_origin() -> Result {
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 75 {
            continue;
        }
        let server = start(version).await?;
        let (ctrl, mut events) = server.connect_with_range(ApiRange::pinned(75)).await?;
        assert_eq!(ctrl.server_version().await?.payload.version, version);
        assert!(!ctrl.supports("session.prompt") && !ctrl.supports("session.cancel_prompt"));
        ctrl.session_bootstrap("all", None, Some(&[]), &[]).await?;
        ctrl.block_creator_list().await?;
        let action = "com.superlogical.fs.rename";
        let actions = ctrl.client_keymap(&[], &[], &[]).await?.payload.actions.ok_or("Missing action list")?;
        assert!(actions.iter().any(|a| a.name == action));
        let (sid, browser, items) = browser(&server, &ctrl).await?;
        let _stream = attach_ui(&server, &ctrl, &sid, &browser).await?;
        ctrl.session_focus_block(&sid, &browser).await?;
        let old = PathBuf::from(&items[1].path);
        let new = old.with_file_name("Z revised.txt");
        let mut previous = None;
        for cancel in [true, false] {
            select_last(&ctrl, &sid, &browser, &items[1]).await?;
            ctrl.client_action(action, None, "api", Some(&sid), Some(&browser), None, None).await?;
            let event = event(&mut events, |e| matches!(e, ControlEvent::ClientPromptRequested(_))).await?;
            let ControlEvent::ClientPromptRequested(prompt) = event else { unreachable!() };
            assert!(prompt.session_id.as_deref() == Some(sid.as_str()) && prompt.block_id.as_deref() == Some(browser.as_str()));
            assert!(prompt.prompt.kind == "input" && !prompt.call_id.is_empty());
            assert!(prompt.action.as_deref() == Some(action));
            assert!(previous.as_ref() != Some(&prompt.call_id));
            assert!(old.is_file() && !new.exists());
            let answer = if cancel { json!({"cancelled":true}) } else { json!({"text":"Z revised.txt"}) };
            ctrl.client_reply_ok(&prompt.call_id, answer).await?;
            previous = Some(prompt.call_id);
        }
        timeout(Duration::from_secs(5), async {
            while !new.is_file() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert!(!old.exists());
        assert!(fs::read(new)? == items[1].name.as_bytes());
        assert!(fs::read(&items[0].path)? == items[0].name.as_bytes());
        ctrl.session_destroy(&sid).await?;
        eprintln!("PASS {version} browser rename prompt targeted, cancelled and answered on API 75");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs the verified preview and snapshots in OLO_REX_TEST_BUILDS"]
async fn pinned_first_open_items_routes_a_file_without_viewer_open() -> Result {
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 59 {
            continue;
        }
        let server = start(version).await?;
        timeout(Duration::from_secs(20), async {
            let owner = pinned(&server, version, maximum).await?;
            owner.block_creator_list().await?;
            let (sid, source, items) = browser(&server, &owner).await?;
            let _browser = attach_ui(&server, &owner, &sid, &source).await?;
            let before = owner.session_view(&sid).await?.payload;
            for revision in [58, 59] {
                let sender = pinned(&server, version, revision).await?;
                sender.session_attach(&sid).await?;
                sender.block_creator_list().await?;
                assert!(!sender.supports("com.superlogical.viewer.open"));
                let result = sender.session_open_items(&sid, &source, &items[1..], 0).await;
                if revision == 58 {
                    assert!(matches!(result, Err(RexError::UnsupportedRevision { selected: 58, required: 59, .. })));
                    assert_eq!(owner.session_view(&sid).await?.payload.revision, before.revision);
                } else {
                    let opened = result?.payload;
                    assert_eq!(opened.flavor, VIEWER);
                    assert!(opened.mime.starts_with("text/") && opened.revision > before.revision);
                    let current = owner.session_view(&sid).await?.payload;
                    assert!(current.revision >= opened.revision);
                    let (tab, _, info) = current.find_block(&opened.block_id).ok_or("Missing API 59 viewer")?;
                    assert!(tab.find_block(&source).is_some());
                    assert!(!owner.capabilities().supports_block(info, "com.superlogical.terminal.write"));
                    let _viewer = attach_ui(&server, &owner, &sid, &opened.block_id).await?;
                    assert_eq!(fs::read(&items[1].path)?, items[1].name.as_bytes());
                }
                sender.close();
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await??;
        eprintln!("PASS {version} refused API 58 and opened one file from API 59");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs verified preview and snapshot builds in OLO_REX_TEST_BUILDS"]
async fn pinned_file_provider_boundaries() -> Result {
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 64 {
            continue;
        }
        let server = start(version).await?;
        timeout(Duration::from_secs(22), file_provider_boundaries(&server, version)).await??;
        eprintln!("PASS {version} selected file, viewer navigation and same-host drop at 58 through 64");
    }
    Ok(())
}

async fn file_provider_boundaries(server: &Scratch, version: &str) -> Result {
    let ctrl = pinned(server, version, 64).await?;
    let creators = ctrl.block_creator_list().await?.payload;
    let file = creators.creators.iter().flat_map(|c| &c.flavors).find(|f| f.flavor == VIEWER).ok_or("No file viewer")?;
    assert!(file.open.iter().any(|claim| claim.many && claim.rank == "fallback" && claim.types.iter().any(|kind| kind == "*/*")));
    assert!(file.drop.iter().any(|k| k == "file"));
    let (sid, browser, items) = browser(server, &ctrl).await?;
    let _browser_stream = attach_ui(server, &ctrl, &sid, &browser).await?;
    select_last(&ctrl, &sid, &browser, &items[1]).await?;
    let before = ctrl.session_view(&sid).await?.payload;
    for revision in 58..=61 {
        let earlier = pinned(server, version, revision).await?;
        earlier.session_attach(&sid).await?;
        earlier.block_creator_list().await?;
        assert_eq!(earlier.supports("session.open_items"), revision >= 59);
        assert_eq!(earlier.supports("com.superlogical.viewer.open"), revision >= 60);
        if revision == 58 {
            let refused = earlier.session_open_items(&sid, &browser, &items, 1).await;
            assert!(matches!(refused, Err(RexError::UnsupportedRevision { selected: 58, required: 59, .. })));
        }
        let refused = earlier.call_block::<Value>("com.superlogical.fs.selected", &sid, &browser, None).await;
        assert!(matches!(refused, Err(RexError::UnsupportedRevision { required: 62, .. })));
        earlier.close();
    }
    let single = pinned(server, version, 62).await?;
    single.session_attach(&sid).await?;
    single.block_creator_list().await?;
    let selection = call(&single, &sid, &browser, "com.superlogical.fs.selected", None).await?;
    assert!(selection["items"][0]["path"].as_str() == Some(items[1].path.as_str()));
    let invalid = single.session_open_items(&sid, &browser, &items, items.len()).await;
    assert!(matches!(invalid, Err(RexError::Protocol(_))));
    assert_eq!(ctrl.session_view(&sid).await?.payload.revision, before.revision);

    let created = single.session_open_items(&sid, &browser, &items[1..], 0).await?.payload;
    assert_eq!(created.flavor, VIEWER);
    assert!(created.mime.starts_with("text/"));
    let viewer = &created.block_id;
    let _viewer_stream = attach_ui(server, &ctrl, &sid, viewer).await?;
    let view = ctrl.session_view(&sid).await?.payload;
    assert!(view.revision >= created.revision && created.revision > before.revision);
    let (tab, _, info) = view.find_block(viewer).ok_or("Missing viewer")?;
    assert!(tab.find_block(&browser).is_some());
    assert_eq!(ctrl.capabilities().preferred_ui(info, &["terminal"]).as_deref(), Some("terminal"));
    assert!(!ctrl.capabilities().supports_block(info, "com.superlogical.terminal.write"));
    let open = json!({"items":items,"index":1});
    let refused = single.call_block::<Value>("com.superlogical.viewer.open", &sid, viewer, Some(open.clone())).await;
    assert!(matches!(refused, Err(RexError::UnsupportedRevision { selected: 62, required: 63, .. })));

    let multi = pinned(server, version, 63).await?;
    multi.session_attach(&sid).await?;
    multi.block_creator_list().await?;
    let opened = call(&multi, &sid, viewer, "com.superlogical.viewer.open", Some(open)).await?;
    assert_ne!(opened["declined"], true);
    call(&multi, &sid, viewer, "com.superlogical.viewer.select_previous", None).await?;
    call(&multi, &sid, viewer, "com.superlogical.viewer.select_next", None).await?;
    let drop = json!({"items":[items[0]]});
    let refused = multi.call_block::<Value>("com.superlogical.viewer.drop", &sid, viewer, Some(drop.clone())).await;
    assert!(matches!(refused, Err(RexError::UnsupportedRevision { selected: 63, required: 64, .. })));
    let dropped = call(&ctrl, &sid, viewer, "com.superlogical.viewer.drop", Some(drop)).await?;
    assert!(dropped["send"].is_null() || dropped["send"].as_array().is_some_and(Vec::is_empty));
    for item in &items {
        assert!(fs::read(&item.path)? == item.name.as_bytes());
    }
    assert!(ctrl.session_view(&sid).await?.payload.find_block(viewer).is_some());
    ctrl.session_destroy(&sid).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs verified preview and snapshot builds in OLO_REX_TEST_BUILDS"]
async fn pinned_browser_shortcuts_and_menus() -> Result {
    for (version, revision) in PINNED_BUILDS {
        if revision < 69 {
            continue;
        }
        let server = start(version).await?;
        timeout(Duration::from_secs(18), shortcuts_and_menus(&server, version, revision)).await??;
        eprintln!("PASS {version} browser and viewer shortcuts, block input and menu boundary at {revision}");
    }
    Ok(())
}

async fn shortcuts_and_menus(server: &Scratch, version: &str, revision: u32) -> Result {
    let ctrl = pinned(server, version, revision).await?;
    ctrl.block_creator_list().await?;
    let actions = ctrl.client_keymap(&[], &[], &[]).await?.payload.actions.ok_or("Missing keymap actions")?;
    let snapshot = revision == 75;
    for (action, key) in [("com.superlogical.fs.select_next", "j"), ("com.superlogical.viewer.select_previous", "[")] {
        let entry = actions.iter().find(|a| a.name == action).ok_or("Missing browser or viewer action")?;
        let trigger = entry.keys.iter().find(|k| k.key == key).ok_or("Missing block key")?;
        assert_eq!(entry.kind.as_deref(), Some("block"));
        if snapshot {
            assert!(trigger.title.is_none() && entry.title.as_ref().is_some_and(|s| !s.is_empty()));
        } else {
            assert!(trigger.title.as_ref().is_some_and(|s| !s.is_empty()));
        }
    }
    assert_eq!(actions.iter().any(|a| a.name == "com.superlogical.fs.select_next" && a.no_palette), snapshot);
    let (sid, browser, items) = browser(server, &ctrl).await?;
    let _browser_stream = attach_ui(server, &ctrl, &sid, &browser).await?;
    select_last(&ctrl, &sid, &browser, &items[1]).await?;
    ctrl.session_focus_block(&sid, &browser).await?;
    // Give the physical key to the focused browser. No terminal.write or
    // second action should be needed to change the selected file.
    let key = KeyEvent { key: "key_k".into(), mods: String::new(), consumed_mods: String::new(), text: "k".into(), unshifted_codepoint: 107, composing: false, action: "press".into() };
    ctrl.block_event(&sid, &browser, BlockEvent::Key(key)).await?;
    timeout(Duration::from_secs(4), async {
        loop {
            let selected = call(&ctrl, &sid, &browser, "com.superlogical.fs.selected", None).await?;
            if selected["items"][0]["name"].as_str() == Some(items[0].name.as_str()) {
                break Ok::<_, Box<dyn std::error::Error>>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let menu = ctrl.call_block::<Value>("com.superlogical.fs.menu", &sid, &browser, None).await;
    if snapshot {
        let menu = menu?.payload;
        let rows = menu["items"].as_array().ok_or("Missing browser menu")?;
        assert!(
            rows.iter().filter_map(|item| item["action"].as_str()).any(|short| { actions.iter().any(|a| a.name.strip_prefix("com.superlogical.fs.") == Some(short)) }),
            "No browser menu action matched the server keymap"
        );
    } else {
        assert!(matches!(menu, Err(RexError::UnsupportedRevision { selected: 69, required: 75, .. })));
    }
    let viewer = ctrl.session_open_items(&sid, &browser, &items, 0).await?.payload;
    assert_eq!(viewer.flavor, VIEWER);
    let _viewer_stream = attach_ui(server, &ctrl, &sid, &viewer.block_id).await?;
    for (block, creator) in [(&browser, "com.superlogical.fs"), (&viewer.block_id, "com.superlogical.viewer")] {
        let reply = call(&ctrl, &sid, block, &format!("{creator}.shortcuts"), None).await?;
        let shortcuts = reply["actions"].as_array().ok_or("Missing shortcuts")?;
        assert!(!shortcuts.is_empty());
        let next = shortcuts.iter().find(|a| a["method"] == "select_next").ok_or("Missing select_next shortcut")?;
        let name = if snapshot { next["action"].as_str().ok_or("Missing action on shortcut")? } else { next["method"].as_str().unwrap() };
        let qualified = format!("{creator}.{name}");
        assert!(actions.iter().any(|a| a.name == qualified && a.kind.as_deref() == Some("block")));
        // Exercise only this fixed, non-destructive action from the reply.
        assert_eq!(name, "select_next");
        ctrl.client_action(&qualified, None, "api", Some(&sid), Some(block), None, None).await?;
    }
    let selected = call(&ctrl, &sid, &browser, "com.superlogical.fs.selected", None).await?;
    assert!(selected["items"][0]["path"].as_str() == Some(items[1].path.as_str()));
    call(&ctrl, &sid, &viewer.block_id, "com.superlogical.viewer.select_previous", None).await?;
    ctrl.session_destroy(&sid).await?;
    Ok(())
}
