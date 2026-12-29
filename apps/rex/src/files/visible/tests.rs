use super::*;

#[test]
fn remote_previews_keep_only_direct_https_in_order_and_never_open_a_forward() {
    let shown = || {
        vec![
            Span::Text("http://one.invalid https://two.invalid/a (https://three.invalid/b). https://two.invalid/a".into()),
            Span::Text("https://localhost:8000/ https://127.0.0.1:8443/ https://[::1]:443/a https://user@example.invalid".into()),
            Span::Text("/work/plan file:///work/a%20file file://another.invalid/work/file ssh://box ftp://example.invalid".into()),
            Span::Named("file:///work/other".into()),
            Span::Named("https://hidden.invalid/\u{202e}txt".into()),
        ]
    };
    let remote = links(shown(), 42, false, "/work", None).unwrap();
    assert_eq!(remote.iter().map(|l| l.target.as_str()).collect::<Vec<_>>(), ["https://two.invalid/a", "https://three.invalid/b"]);
    assert!(remote.iter().all(|l| !l.file && l.owner == 42));
    let local = links(shown(), 43, true, "/work", None).unwrap();
    assert!(local.iter().any(|l| !l.file && l.target == "http://one.invalid"));
    let files = local.iter().filter(|l| l.file).map(|l| l.target.as_str()).collect::<Vec<_>>();
    assert_eq!(files, ["/work/plan", "/work/a file", "/work/other"]);
    assert!(links(Vec::new(), 43, true, "", None).unwrap().is_empty());
}

#[test]
fn the_visible_list_skips_history_concealed_text_and_text_behind_a_named_link() {
    let mut b = BlockRuntime::new(30, 8, &TerminalTheme::default());
    b.terminal.vt_write(b"https://gone.invalid\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n");
    b.terminal.vt_write(b"https://first.invalid/longer/than/one/row\r\n");
    b.terminal.vt_write(b"\x1b[8mhttps://concealed.invalid\x1b[0m\r\n");
    b.terminal.vt_write(b"\x1b]8;;https://real.invalid\x1b\\https://mask.invalid\x1b]8;;\x1b\\\r\n");
    b.frame.capture(&mut b.render_state, &b.terminal).unwrap();
    let choices = links(viewport(&b).unwrap(), b.frame.owner, false, "", None).unwrap();
    assert_eq!(choices.iter().map(|l| l.target.as_str()).collect::<Vec<_>>(), ["https://first.invalid/longer/than/one/row", "https://real.invalid"]);
}

#[test]
fn a_held_frame_never_offers_an_osc_target_from_a_later_grid() {
    let mut b = BlockRuntime::new(70, 8, &TerminalTheme::default());
    let read = |block: &BlockRuntime| {
        let found = links(viewport(block).unwrap(), block.frame.owner, false, "", None).unwrap();
        found.into_iter().map(|l| l.target).collect::<Vec<_>>()
    };
    b.terminal.vt_write(b"\x1b]8;;https://old.invalid\x1b\\Manual\x1b]8;;\x1b\\ https://shown.invalid");
    b.frame.capture(&mut b.render_state, &b.terminal).unwrap();
    assert_eq!(read(&b), ["https://old.invalid", "https://shown.invalid"]);
    let now = Instant::now();
    // The label is unchanged. Comparing only the visible characters would accept the new target.
    b.terminal.vt_write(b"\x1b[?2026h\r\x1b]8;;https://next.invalid\x1b\\Manual\x1b]8;;\x1b\\");
    assert!(b.held(now, true).is_some());
    assert_eq!(b.terminal.hyperlink_at_viewport(0, 0).as_deref(), Some("https://next.invalid"));
    assert_eq!(read(&b), ["https://shown.invalid"]);
    b.terminal.vt_write(b"\x1b[?2026l");
    assert_eq!(b.held(now, true), None);
    assert_eq!(read(&b), ["https://shown.invalid"]);
    b.frame.capture(&mut b.render_state, &b.terminal).unwrap();
    assert_eq!(read(&b), ["https://next.invalid", "https://shown.invalid"]);
}

#[test]
fn a_replaced_pane_never_opens_the_link_that_was_on_the_previous_screen() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = crate::hub::files::install_test_pane(&hub, ctrl);
        let pane = hub.file_pane(&key).unwrap();
        let make = || {
            let mut b = BlockRuntime::new(60, 8, &TerminalTheme::default());
            b.terminal.vt_write(b"https://example.invalid");
            b.frame.capture(&mut b.render_state, &b.terminal).unwrap();
            b
        };
        *pane.block.lock().unwrap() = make();
        let first = pane.visible_links().unwrap().remove(0);
        *pane.block.lock().unwrap() = make();
        assert_eq!(pane.still_visible(&first).await.unwrap_err(), GONE);
        pane.block.lock().unwrap().password_prompt = true;
        assert!(pane.visible_links().is_err());
        assert!(peer.try_recv().is_err());
    });
}
