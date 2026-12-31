use super::*;
use olo_kit::lint::{Lint, drawn, until_drawn};
use olo_secret_vault::Item;

struct Desk(Surface);

impl View for Desk {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        self.0.element()
    }
}

fn settled(window: &WindowHandle<Desk>) {
    until_drawn(window, "the current vault list", |desk, cx| {
        let v = desk.0.pane.read(cx);
        v.status.ready && v.filter.is_none()
    });
}

fn test_vault(rt: &tokio::runtime::Runtime) -> WindowHandle<Desk> {
    let items = ["Cedar", "Rowan"].map(|name| Item { id: name.into(), name: name.into(), source: Source::Custom, grants: vec![Grant { scope: Scope::Everywhere, until: None }] });
    test_vault_with_status(rt, Status { ready: true, items: items.into(), ..Default::default() })
}

fn test_vault_with_status(rt: &tokio::runtime::Runtime, status: Status) -> WindowHandle<Desk> {
    let passwords = [("Mail", "North"), ("Build", "South")].map(|(name, account)| vault::Password { id: name.into(), name: name.into(), vault: "Work".into(), username: account.into() });
    let client = vault::test_picker(rt.handle().clone(), status, passwords.into());
    olo_kit::open_window(WindowOptions::new("Secrets Vault", 820., 514.), move |cx| {
        let layout = Layout {
            rex: true,
            link_at_bottom: true,
            tools: vec![Tool::Passwords, Tool::Access, Tool::History, Tool::Share, Tool::Revoke],
            pages: vec![Page::Entries, Page::Access, Page::History],
            sections: vec![VaultSection::Search, VaultSection::Tools, VaultSection::Entries, VaultSection::Status],
            accounts: true,
            source: false,
            minutes: vec![15, 60],
            all_hosts: true,
            always: false,
            custom: true,
        };
        Desk(Surface { pane: cx.new_view(|cx| Vault::new(layout, client, None, cx)) })
    })
}

#[test]
fn changing_tabs_and_layers_keeps_only_the_visible_selection_and_refreshes_the_open_picker() {
    if !crate::ui::client_tests::isolated(std::thread::current().name().unwrap(), true) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let window = test_vault(&rt);
    settled(&window);
    window.update(|desk, cx| {
        assert!(desk.0.command("vault-tool-SelectAll", cx));
        desk.0.pane.update(cx, |v, cx| {
            // Both inputs arrive in one window turn. The search worker can only deliver its rows later.
            v.query.update(cx, |q, cx| q.set_text("Rowan", cx));
            v.rebuild(cx);
            v.navigate(1, cx);
        });
    });
    settled(&window);
    window.update(|desk, cx| desk.0.pane.update(cx, |v, cx| v.show_access(true, cx)));
    settled(&window);
    window.update(|desk, cx| {
        let mut layout = desk.0.pane.update(cx, |v, cx| {
            assert_eq!(v.page, Page::Access);
            assert_eq!(v.rows.len(), 1);
            assert_eq!(v.rows[0].cells[0], "Rowan");
            v.navigate(2, cx);
            assert_eq!(v.page, Page::History);
            v.layout.clone()
        });
        // History still has a menu command, but it is no longer a tab.
        layout.pages.pop();
        desk.0.configure(&layout, cx);
    });
    settled(&window);
    let picker = drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| {
            let v = desk.0.pane.read(cx);
            assert_eq!(v.page, Page::Entries);
            assert_eq!(v.query.read(cx).text(), "Rowan");
            assert_eq!(v.item_ids(), ["Rowan"]);
            assert!(desk.0.command("vault-tool-Passwords", cx));
            desk.0.pane.read(cx).dialog.as_ref().unwrap().window.clone()
        })
        .unwrap()
    });
    until_drawn(&picker, "the two Passwords fields", |v, _| v.job.is_none() && v.status.passwords.is_some() && v.filter.is_none());
    picker.update(|v, cx| {
        v.query.focus(cx);
        v.query.update(cx, |q, cx| q.set_text("South", cx));
        v.rebuild(cx);
    });
    until_drawn(&picker, "the filtered Passwords list", |v, _| v.filter.is_none());
    picker.update(|v, cx| {
        assert!(v.query.is_focused(cx));
        assert_eq!(v.rows.len(), 1);
        v.list.select_row(0);
        assert!(v.status_line().contains("South"));
    });
    drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| {
            let mut layout = desk.0.pane.read(cx).layout.clone();
            layout.sections.retain(|s| *s != VaultSection::Search);
            layout.accounts = false;
            desk.0.configure(&layout, cx);
        })
        .unwrap()
    });
    until_drawn(&picker, "the same picker after the layer change", |v, _| v.filter.is_none());
    picker.update(|v, cx| {
        assert!(v.list.is_focused(cx));
        assert_eq!(v.rows.len(), 2);
        assert!(v.status_line().contains("Build") && !v.status_line().contains("South"));
    });
    drawn(&picker, |_| ());
    picker.close();
    window.close();
}

#[test]
fn edit_stays_on_the_toolbar_beside_search_for_a_multiple_selection() {
    if !crate::ui::client_tests::isolated_in(std::thread::current().name().unwrap(), true, Some("de")) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let window = test_vault(&rt);
    settled(&window);
    window.update(|desk, cx| {
        let mut layout = desk.0.pane.read(cx).layout.clone();
        layout.tools = vec![Tool::New, Tool::Passwords, Tool::Share, Tool::Access, Tool::Revoke, Tool::Edit, Tool::Delete, Tool::History];
        desk.0.configure(&layout, cx);
    });
    settled(&window);
    drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| assert!(desk.0.command("vault-tool-SelectAll", cx))).unwrap();
        // Make room for these translated buttons, More and a 220 pt
        // search field. Reserving the full 260 pt would hide Edit.
        let commands = ["New Secret…", "Add from Passwords…", "Share…", "Access…", "Revoke…", "Edit…"];
        let buttons: f32 = commands.into_iter().map(|s| Button::new(s).min_width(0.).natural_width() + m::SPACING).sum();
        let more = Button::new("More").menu().min_width(0.).natural_width();
        let width = 2. * (m::SPACING + m::WINDOW_INSET) + buttons + more + m::SPACING + 220.;
        cx.resize_window(olo_kit::size(px(width), px(560.)));
    });
    olo_kit::lint::settle(&window);
    drawn(&window, |cx| {
        assert!(agent::tree(cx).nodes.is_empty());
        let nodes = cx.agent_nodes();
        let name = words::ellipsis(words::of("Edit…"));
        let edit = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_ref() == Some(&name)).expect("Edit on the toolbar");
        let search = nodes.iter().find(|n| n.name.as_ref() == Some(&words::of("Search entries"))).expect("Entries search field");
        assert!(edit.bounds.right() < search.bounds.left() && search.bounds.size.width >= px(180.));
        cx.click_at(edit.bounds.center());
    });
    // Check only the public result of the click. Next advances to the
    // second selected entry. Neither protected window publishes its tree.
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let editors = olo_kit::ask_windows_with(until.saturating_duration_since(Instant::now()), |cx, reply| {
            if cx.window_title() == words::of("Edit Secrets") {
                cx.flush_then(move |cx| {
                    let next = cx.agent_nodes().iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref() == Some(&words::of("Next")));
                    let _ = reply.send(next && agent::tree(cx).nodes.is_empty());
                });
            }
        });
        if !editors.is_empty() {
            assert_eq!(editors, [true]);
            break;
        }
        assert!(Instant::now() < until, "Clicking Edit did not open the editor");
        std::thread::yield_now();
    }
    window.close();
}

#[test]
fn the_share_dialog_keeps_its_fields_in_place_as_the_number_changes() {
    if !crate::ui::client_tests::isolated_in(std::thread::current().name().unwrap(), true, Some("en")) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let window = test_vault(&rt);
    settled(&window);
    let share = drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| {
            assert!(desk.0.command("vault-tool-SelectAll", cx));
            assert!(desk.0.command("vault-tool-Share", cx));
            desk.0.pane.read(cx).dialog.as_ref().unwrap().window.clone()
        })
        .unwrap()
    });
    until_drawn(&share, "the sharing destinations", |v, _| v.filter.is_none());
    let mut original = None;
    for (unit, singular, plural) in [(0, "minute", "minutes"), (1, "hour", "hours"), (2, "day", "days")] {
        share.update(move |v, cx| {
            v.lifetime = Some(Choice::Custom);
            v.unit = unit;
            cx.invalidate();
        });
        for (number, expected) in [("1", singular), ("2", plural)] {
            // Use the field's change event. The owner must repaint the menu as the person types.
            share.update(move |v, cx| v.duration.update(cx, |field, cx| field.replace_all(number, cx)));
            let bounds = drawn(&share, move |cx| {
                // The test can measure its own controls. The protected window publishes none of them.
                assert!(agent::tree(cx).nodes.is_empty());
                let nodes = cx.agent_nodes();
                let find = |role: &str, name: &str| {
                    let mut matches = nodes.iter().filter(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == name));
                    let node = matches.next().unwrap_or_else(|| panic!("Missing {name}"));
                    assert!(matches.next().is_none() && !node.bounds.is_empty());
                    node
                };
                let lifetime = find("ComboBox", "Share For");
                let amount = find("PasswordInput", "Number");
                let units = find("ComboBox", "Units");
                assert!(amount.value.is_none());
                assert_eq!(units.value.as_ref().map(|v| v.as_str()), Some(expected));
                [lifetime.bounds, amount.bounds, units.bounds]
            });
            assert_eq!(bounds, *original.get_or_insert(bounds), "{number} {expected}");
        }
    }
    share.close();
    window.close();
}

#[test]
fn access_distinguishes_session_end_and_history_records_requests_before_delivery() {
    use olo_secret_vault::{Action as ChangeKind, Audit};

    if !crate::ui::client_tests::isolated_in(std::thread::current().name().unwrap(), true, Some("en")) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let host = Scope::Host { host: "offline".into() };
    let session = Scope::Session { host: "offline".into(), session: "studio".into() };
    let deadline = now() + 3600;
    let grants = vec![
        Grant { scope: session.clone(), until: None },
        Grant { scope: host.clone(), until: None },
        Grant { scope: Scope::Session { host: "offline".into(), session: "timed".into() }, until: Some(deadline) },
        Grant { scope: Scope::Session { host: "offline".into(), session: "old".into() }, until: Some(1) },
    ];
    let items = vec![Item { id: "cedar".into(), name: "Cedar".into(), source: Source::Custom, grants }];
    let audit = vec![
        Audit { revision: 1, at: 1, action: ChangeKind::Revoke, ids: vec!["cedar".into()], scope: Some(Scope::Everywhere), until: None },
        Audit { revision: 2, at: 2, action: ChangeKind::Share, ids: vec!["cedar".into()], scope: Some(session), until: None },
        Audit { revision: 3, at: 3, action: ChangeKind::SetHost { permitted: false }, ids: vec![], scope: Some(host.clone()), until: None },
        Audit { revision: 4, at: 4, action: ChangeKind::SetHost { permitted: true }, ids: vec![], scope: Some(host), until: None },
    ];
    let window = test_vault_with_status(&rt, Status { ready: true, items, audit, ..Default::default() });
    settled(&window);
    window.update(|desk, cx| desk.0.pane.update(cx, |v, cx| v.navigate(1, cx)));
    settled(&window);
    window.update(move |desk, cx| {
        desk.0.pane.update(cx, |v, cx| {
            let expires = v.rows.iter().map(|r| r.cells[2].as_str()).collect::<Vec<_>>();
            assert_eq!(expires, ["Session end", "Always", rows::time(deadline).as_str(), "Expired"]);
            v.navigate(2, cx);
        });
    });
    settled(&window);
    window.update(|desk, cx| {
        let v = desk.0.pane.read(cx);
        let changes = v.rows.iter().map(|r| r.cells[0].as_str()).collect::<Vec<_>>();
        assert_eq!(changes, ["Resume requested", "Pause requested", "Sharing requested · Cedar", "Revocation requested · Cedar"]);
    });
    window.close();
}

#[test]
fn host_sync_distinguishes_pending_changes_from_a_confirmed_pause() {
    if !crate::ui::client_tests::isolated_in(std::thread::current().name().unwrap(), true, Some("en")) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let mut host = vault::Host::offline_for_test();
    let window = test_vault_with_status(&rt, Status { ready: true, hosts: vec![host.clone()], ..Default::default() });
    settled(&window);
    window.update(|desk, cx| {
        let mut layout = desk.0.pane.read(cx).layout.clone();
        layout.tools.push(Tool::Hosts);
        layout.pages.push(Page::Hosts);
        desk.0.configure(&layout, cx);
        assert!(desk.0.command("vault-tool-Hosts", cx));
    });
    settled(&window);
    window.update(|desk, cx| assert!(desk.0.command("vault-tool-SelectAll", cx)));

    let check = |expected: &'static str, resume| {
        settled(&window);
        drawn(&window, move |cx| {
            // Only the synthetic host is shown. Private rows deliberately
            // omit their text from both agent trees and layout reviews.
            assert!(agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            assert!(nodes.iter().any(|n| n.role == "Row" && n.selected == Some(true)));
            let label = words::ellipsis(words::of("Resume Access…"));
            let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref() == Some(&label)).expect("Resume Access");
            assert_eq!(button.enabled, resume);
            cx.update_main_view(|desk: &mut Desk, cx| {
                let pane = desk.0.pane.read(cx);
                assert_eq!(pane.rows.len(), 1);
                assert_eq!(pane.rows[0].cells[1], expected);
            })
            .unwrap();
        });
    };
    let deliver = |host: &vault::Host| {
        let status = Arc::new(Status { ready: true, hosts: vec![host.clone()], ..Default::default() });
        window.update(move |desk, cx| desk.0.pane.update(cx, |v, cx| v.message(Event::Changed(status), cx)));
    };
    check("Offline · Changes pending", false);
    host.paused = true;
    host.can_pause = false;
    deliver(&host);
    check("Pause pending · Offline", false);
    host.state = Delivery::Sending;
    deliver(&host);
    check("Pause pending", false);
    host.state = Delivery::Failed;
    deliver(&host);
    check("Pause pending · Sync failed", false);
    host.state = Delivery::Synced;
    host.pending = false;
    host.can_resume = true;
    deliver(&host);
    check("Access paused", true);
    host.recovering = true;
    deliver(&host);
    check("Paused after restore", true);
    host.paused = false;
    host.recovering = false;
    host.can_resume = false;
    host.can_pause = true;
    host.protected = Some(false);
    deliver(&host);
    check("Synced · In memory", false);
    window.close();
}
