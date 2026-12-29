use super::*;

#[test]
fn browser_submenus_preserve_disabled_items_and_dispatch_metadata() {
    // The API 75 menu contains short action names. It can nest the
    // same action with different arguments and availability.
    let rows = json!([
        {"title":"Open","action":"open"},
        {"title":"Arrange","items":[
            {"title":"Order","items":[
                {"title":"By size","action":"sort","args":{"by":"size"},"checked":true},
                {"title":"By date","action":"sort","args":{"by":"date"},"disabled_reason":"No date"}
            ]},
            {"separator":true},
            {"title":"Remove","action":"delete","destructive":true}
        ]},
        {"title":"Wrong namespace","action":"client.window.close"},
        {"title":"Invalid arguments","action":"rename","args":"invalid"}
    ]);
    let mut actions = Vec::new();
    let menu = add_rows(Menu::new(""), rows.as_array().unwrap(), &mut actions, 0);
    let [_, olo_kit::MenuItem::Submenu(arrange)] = menu.items.as_slice() else { panic!("Missing the Arrange submenu") };
    let [olo_kit::MenuItem::Submenu(order), olo_kit::MenuItem::Separator, _] = arrange.items.as_slice() else { panic!("Missing the Order submenu or separator") };
    let [olo_kit::MenuItem::Action(size), olo_kit::MenuItem::Action(date)] = order.items.as_slice() else { panic!("Missing a nested action") };
    assert!(size.checked && size.enabled && !date.checked && !date.enabled);
    let entries = menu.entries("rex");
    let commands: Vec<_> = entries.entries.iter().map(|e| (e.command.as_str(), e.enabled)).collect();
    assert_eq!(commands, [("files.browser.0", true), ("files.browser.1", true), ("files.browser.2", false), ("files.browser.3", true)]);
    assert_eq!(actions.len(), 4);
    assert_eq!(actions[0].name, "com.superlogical.fs.open");
    assert_eq!(actions[1].name, "com.superlogical.fs.sort");
    assert_eq!(actions[1].args, Some(json!({"by":"size"})));
    assert_eq!(actions[2].args, Some(json!({"by":"date"})));
    assert!(actions[3].destructive && actions[3].name == "com.superlogical.fs.delete");
}

#[test]
fn dropping_an_unpolled_link_request_closes_its_prompt() {
    let (send, receive) = oneshot::channel::<bool>();
    let (closed, mut noticed) = oneshot::channel();
    let prompt = Prompt {
        permit: Permit::default(),
        receive,
        dismiss: Some(Box::new(move || {
            let _ = closed.send(());
        })),
    };
    let provider = ProviderRun::pending(async move { Ok(json!(prompt.answer().await?)) });
    drop(provider);
    assert!(noticed.try_recv().is_ok());
    assert!(send.is_closed());
}

#[tokio::test]
async fn declining_a_remote_link_differs_from_a_failed_launch() {
    for choice in [None, Some(1), Some(0)] {
        let (send, receive) = oneshot::channel();
        send.send(choice).unwrap();
        let prompt = Prompt { receive, permit: Permit::default(), dismiss: None };
        let run = ProviderRun::reviewed(prompt.confirm_link(), async move {
            assert_eq!(choice, Some(0), "opening requires approval");
            Err("No viewer".to_owned())
        });
        let error = run.finish().await.unwrap_err();
        if choice == Some(0) {
            assert_eq!((error.code, error.message.as_str()), ("internal", "No viewer"));
        } else {
            assert_eq!((error.code, error.message.as_str()), ("refused", "Opening the link was cancelled."));
        }
    }
}

#[tokio::test]
async fn cancelling_a_file_or_photo_panel_does_not_submit_an_empty_batch() {
    for result in [PanelResult::Cancelled, PanelResult::Several(vec![])] {
        let (send, receive) = oneshot::channel();
        let prompt = Prompt { receive, permit: Permit::default(), dismiss: None };
        file_selection(result, send);
        assert_eq!(prompt.answer().await.unwrap_err(), "The dialog closed.");
    }
    let files = vec![PathBuf::from("later"), PathBuf::from("earlier")];
    let (send, receive) = oneshot::channel();
    file_selection(PanelResult::Several(files.clone()), send);
    assert_eq!(receive.await.unwrap(), files);
}

#[tokio::test]
async fn a_late_picker_answer_cannot_start_a_file_operation() {
    for expired in [false, true] {
        let deadline = if expired { Instant::now() } else { Instant::now() + Duration::from_secs(30) };
        let (permit, submission) = Permit::test(deadline);
        let (send, receive) = oneshot::channel();
        let prompt = Prompt { receive, permit, dismiss: None };
        send.send(PathBuf::from("/selected file")).unwrap();
        if !expired {
            submission.cancel();
        }
        assert!(prompt.answer().await.is_err());
    }
}

#[test]
fn quick_look_keeps_the_active_end_of_a_range_and_rejects_mixed_and_duplicate_rows() {
    let row = |name: &str| Row { name: name.into(), path: name.into(), file: true, link: false, recent: false };
    let mut rows = [row("/a"), row("/b"), row("/c")];
    let mut list = olo_kit_base::list::ListState { multiple: true, ..Default::default() };
    list.select(2);
    list.move_to(0, true);
    assert_eq!(preview_start(&rows, &list, true), Ok(0));
    list.select(0);
    list.move_to(2, true);
    assert_eq!(preview_start(&rows, &list, true), Ok(2));
    rows[1].file = false;
    assert!(preview_start(&rows, &list, true).is_err());
    rows[1].file = true;
    rows[1].recent = true;
    assert!(preview_start(&rows, &list, false).is_err());
    rows[1].path = "/a".into();
    assert!(preview_start(&rows, &list, true).is_err());
    let many = (0..=PREVIEW_LIMIT).map(|i| row(&format!("/{i}"))).collect::<Vec<_>>();
    list.select_all(many.len());
    assert!(preview_start(&many, &list, true).is_err());
}

#[test]
fn the_path_picker_keeps_recent_files_out_of_directory_changes() {
    let dir =
        Directory { path: "/".into(), home: String::new(), entries: Vec::new(), truncated: false, recent: vec![("/work".into(), false), ("/work/File".into(), true), ("/.draft/note".into(), true)] };
    let folders = recent_rows(&dir, PathAction::Change, "", true);
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].path, "/work");
    let picks = recent_rows(&dir, PathAction::Insert, "fi", false);
    assert!(picks[0].file && picks[0].recent);
    assert_eq!(picks[0].path, "/work/File");
    assert_eq!(recent_rows(&dir, PathAction::Insert, "", false).len(), 2);
    assert_eq!(recent_rows(&dir, PathAction::Insert, "", true).len(), 3);
}

#[test]
fn folder_transfer_commands_require_a_remote_pane_and_the_selected_file() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, mut peer) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    hub.rt.block_on(async {
        let offer = async {
            let (call, reply) = peer.recv().await.unwrap();
            assert_eq!(call["method"], "block_creator.list");
            reply
                .send(json!({"creators":[{
                    "name":"com.superlogical.fs","flavors":[{"flavor":"com.superlogical.fs.fs"}],
                    "api":{"methods":{"download_begin":{},"upload_begin":{}}}
                }]}))
                .unwrap();
        };
        let (catalog, _) = tokio::join!(ctrl.block_creator_list(), offer);
        catalog.unwrap();
    });
    let key = crate::hub::files::install_test_pane(&hub, ctrl);
    let mut files = FileMenu { serial: 8, pane: Some(hub.file_pane(&key).unwrap()), selected: false };
    hub.state.lock().unwrap().blocks[&key].lock().unwrap().pwd = "/plans".into();
    assert_eq!(files.transfer(UPLOAD_FOLDER).as_deref(), Some("files.menu.8:files.upload_folder"));
    assert_eq!(files.command("8:files.upload_folder", Some(&key)), Some(UPLOAD_FOLDER));
    assert!(files.transfer(DOWNLOAD).is_none());
    files.selected = true;
    assert_eq!(files.transfer(DOWNLOAD).as_deref(), Some("files.menu.8:files.download"));
    assert!(files.command("8:files.download", Some(&key)).is_none(), "selection disappeared");
    hub.state.lock().unwrap().hosts.get_mut(&key.host_key).unwrap().is_local = true;
    files.pane = Some(hub.file_pane(&key).unwrap());
    assert!(files.transfer(UPLOAD_FOLDER).is_none() && files.transfer(DOWNLOAD).is_none());
}

#[test]
fn file_menu_rejects_old_commands_and_a_lost_selection() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _peer) = hub.rt.block_on(hub.test_requests());
    let key = crate::hub::files::install_test_pane(&hub, ctrl);
    let mut menu = FileMenu { serial: 3, pane: Some(hub.file_pane(&key).unwrap()), selected: false };
    assert_eq!(menu.command("3:pane.copy_id", Some(&key)), Some("pane.copy_id"));
    assert_eq!(menu.command("2:pane.copy_id", Some(&key)), None);
    assert_eq!(menu.command("3:pane.copy_id", None), None);
    assert_eq!(menu.command("3:pane.close", Some(&key)), None);
    assert_eq!(menu.command("3:pane.insert_file", Some(&key)), None, "the terminal’s input stream is not ready");
    let other = BlockKey { host_key: "another".into(), ..key.clone() };
    assert_eq!(menu.command("3:pane.copy_id", Some(&other)), None);
    menu.selected = true;
    assert_eq!(menu.command("3:files.quick_look", Some(&key)), None, "do not replace a lost selection with the path picker");
    menu.selected = false;
    let (ctrl, _next) = hub.rt.block_on(hub.test_requests());
    hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(ctrl);
    assert_eq!(menu.command("3:pane.copy_id", Some(&key)), None, "a new connection can reuse the same pane ID");
}
