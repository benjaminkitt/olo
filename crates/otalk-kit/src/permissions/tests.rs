use super::*;
use crate::{ChangeRequest, ReviewWindow, drafts::Owner};
use anyhow::Result;
use olo_kit::lint::{self, Lint};

use std::sync::atomic::{AtomicBool, Ordering};

struct Host(Option<AtomicBool>);

impl TrustedHost for Host {
    fn permissions(&self) -> Result<Vec<Permission>> {
        let Some(allowed) = &self.0 else { return Ok(Vec::new()) };
        let articles = Permission { label: "Read articles".into(), detail: None, operation: "articles".into(), can_revoke: false };
        let mut books = Permission { label: "Read books".into(), detail: Some("Title and author".into()), operation: "books".into(), can_revoke: allowed.load(Ordering::Acquire) };
        Ok(if books.can_revoke {
            books.label = format!("{} · Read books · {}", "Annual reports and correspondence for the northern branch", tr!("Always allowed"));
            vec![articles, books]
        } else {
            vec![books, articles]
        })
    }

    fn review(&self, operation: &str, revoke: bool, _: ReviewWindow) -> Result<()> {
        let allowed = self.0.as_ref().expect("An unrelated record review opened for a remembered grant.");
        anyhow::ensure!(operation == "books");
        allowed.store(!revoke, Ordering::Release);
        Ok(())
    }

    fn compare(&self, _: &str) -> Result<String> {
        unreachable!()
    }

    fn stop_preview(&self, _: &str) -> Result<()> {
        unreachable!()
    }

    fn ask(&self, _: &ChangeRequest) -> Result<Option<String>> {
        unreachable!()
    }
}

fn click<V: View>(window: &WindowHandle<V>, label: &'static str) {
    lint::drawn(window, move |cx| {
        let nodes = cx.agent_nodes();
        let at = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_ref().map(SharedString::as_str) == Some(label)).expect(label).bounds.center();
        cx.click_at(at);
    });
}

fn confirmation(window: &WindowHandle<Access>, expected: &'static str) -> WindowHandle<Alert> {
    click(window, tr!("Revoke Access…"));
    lint::until_drawn(window, "a protected confirmation", |v, _| v.question.is_some());
    let alert = lint::drawn(window, |cx| cx.update_main_view(|v: &mut Access, _| v.question.as_ref().unwrap().window.clone()).unwrap());
    lint::drawn(&alert, move |cx| {
        assert!(olo_kit::agent::tree(cx).nodes.is_empty());
        let nodes = cx.agent_nodes();
        let message = nodes.iter().filter_map(|n| n.name.as_ref().map(SharedString::as_str)).collect::<Vec<_>>().join(" ");
        assert!(message.contains("Ledger (budget)") && message.contains(expected), "{message}");
    });
    alert
}

#[test]
fn a_record_decision_refreshes_its_label_without_selecting_a_different_operation() {
    let _lint = Lint::new();
    let host = Arc::new(Host(Some(AtomicBool::new(false))));
    let window = open("Library", host.clone(), Owner::Document(1), None, RememberedAccess::default());
    let ready = || lint::until_drawn(&window, "the selected record permission", |v, _| v.available());
    ready();
    click(&window, tr!("Review…"));
    lint::until_drawn(&window, "the saved record caption", |v, cx| {
        v.available() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|s| s.contains(tr!("Always allowed"))))
    });
    let nodes = lint::nodes(&window);
    let label = nodes.iter().find(|n| n.role == "ComboBox").unwrap().value.as_deref().unwrap();
    assert!(label.contains("Read books"));
    assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(label)));
    assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some("Title and author")));
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some(tr!("Access updated."))));
    click(&window, tr!("Revoke…"));
    lint::until_drawn(&window, "the revoked record caption", |v, cx| {
        v.available() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|s| s.as_str() == "Read books"))
    });
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(tr!("Access revoked."))));
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(tr!("Revoke…")) && !n.enabled));
    window.update(|v, cx| v.window_activated(false, cx));
    host.0.as_ref().unwrap().store(true, Ordering::Release);
    window.update(|v, cx| v.window_activated(true, cx));
    lint::until_drawn(&window, "the outside change after returning to Access", move |_, cx| {
        cx.agent_nodes().iter().any(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|s| s.contains(tr!("Always allowed"))))
    });
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(tr!("Access revoked."))));
    window.close();
}

#[test]
fn only_the_confirmed_grant_is_revoked_even_when_the_app_declares_no_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = RememberedAccess::open(dir.path(), "default", "budget", "local");
    store.remember("model:tables", "Tables").unwrap();
    let window = open("Ledger (budget)", Arc::new(Host(None)), Owner::Document(1), None, store.clone());
    let ready = || lint::until_drawn(&window, "the refreshed access list", |v, _| v.ready());
    ready();
    let nodes = lint::nodes(&window);
    let controls = tr!("Use {} controls", tr!("Tables"));
    assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref() == Some(controls.as_str())));
    assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(tr!("Review…"))));

    click(&confirmation(&window, tr!("Tables")), tr!("Cancel"));
    ready();
    assert!(store.allows("model:tables"));

    // The same label can represent a different decision by the time
    // the person presses Revoke in an older question.
    let old = confirmation(&window, tr!("Tables"));
    store.revoke("model:tables").unwrap();
    store.remember("model:tables", "Tables").unwrap();
    click(&old, tr!("Revoke"));
    ready();
    assert!(store.allows("model:tables"));

    store.remember("agent:inspect", "Read Documents").unwrap();
    window.messenger().send(Msg::Reload);
    lint::until_drawn(&window, "the additional agent permission", |v, cx| v.ready() && cx.agent_nodes().iter().filter(|n| n.role == "Row").count() == 2);
    click(&confirmation(&window, tr!("Tables")), tr!("Revoke"));
    ready();
    assert!(!store.allows("model:tables"));
    assert!(store.allows("agent:inspect"));
    let nodes = lint::nodes(&window);
    assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains(tr!("Read Documents")))));
    assert!(!nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("agent:inspect") || s.contains(&controls))));

    let pending = confirmation(&window, tr!("Read Documents"));
    store.revoke("agent:inspect").unwrap();
    window.messenger().send(Msg::Reload);
    lint::until_drawn(&window, "the updated empty panel", |v, cx| v.ready() && !cx.agent_nodes().iter().any(|n| n.role == "Row"));
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    let id = pending.id();
    while !olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), move |cx, reply| {
        if cx.window_id() == id {
            let _ = reply.send(());
        }
    })
    .is_empty()
    {
        assert!(std::time::Instant::now() < deadline, "the obsolete confirmation remained open");
    }
    window.close();
}

#[test]
fn revoking_ssh_forwarding_shows_the_full_account_only_to_the_person() {
    use std::os::unix::fs::PermissionsExt;
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_some()
    {
        return;
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = RememberedAccess::open(dir.path(), "default", "budget", "local");
    let key = format!("ssh:forward:{}", "b".repeat(64));
    let account = "accounting@inventory-reports.accounts.regional-offices.archives.example.invalid:2222";
    let original = format!("{account} (b6b7e183-34e1-424c-9b98-b8b0ad36da68)");
    store.remember(&key, &original).unwrap();
    let window = open("Ledger (budget)", Arc::new(Host(None)), Owner::Document(1), None, store.clone());
    let rows = || lint::drawn(&window, |cx| cx.agent_nodes().iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_ref().map(|s| s.to_string())).collect::<Vec<_>>());
    lint::until_drawn(&window, "the SSH permission", |v, _| v.ready());
    assert_eq!(lint::drawn(&window, |cx| cx.window_title().to_string()), "Access · Ledger (budget)");
    assert_eq!(rows(), [format!("SSH agent for {account}")]);
    assert!(lint::nodes(&window).is_empty());

    // An alias sorts before the selected host and changes both captions.
    let other = format!("ssh:forward:{}", "a".repeat(64));
    let alias = format!("{account} (a00e3270-e976-47fb-9a2a-e1ab696c2392)");
    store.remember(&other, &alias).unwrap();
    let accounts = olo_rex::app_ssh::review_accounts(&store.list());
    let alias = accounts[0].as_ref().unwrap();
    let chosen = accounts[1].clone().unwrap();
    assert_ne!(&chosen, alias);
    window.messenger().send(Msg::Reload);
    lint::until_drawn(&window, "both saved SSH accounts", |v, cx| v.ready() && cx.agent_nodes().iter().filter(|n| n.role == "Row").count() == 2);
    assert_eq!(rows(), [format!("SSH agent for {alias}"), format!("SSH agent for {chosen}")]);

    assert!(words::set("de"));
    olo_kit::refresh_all_windows();
    lint::until_drawn(&window, "the German access panel", |v, cx| v.ready() && cx.window_title().as_str() == "Zugriff · Ledger (budget)");
    assert_eq!(rows(), [format!("SSH-Agent für {alias}"), format!("SSH-Agent für {chosen}")]);
    assert!(lint::nodes(&window).is_empty());
    let question = confirmation(&window, account);
    assert_eq!(lint::drawn(&question, |cx| cx.window_title().to_string()), "Zugriff widerrufen?");
    assert!(words::set("en"));
    olo_kit::refresh_all_windows();
    lint::until_drawn(&question, "the same question in English", |_, cx| cx.window_title().as_str() == "Revoke Access?");
    lint::drawn(&question, move |cx| {
        assert!(olo_kit::agent::tree(cx).nodes.is_empty());
        let account = format!("SSH agent for {chosen}");
        assert!(cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains(&account))));
    });
    click(&question, tr!("Revoke"));
    let observed = store.clone();
    lint::until_drawn(&window, "the revoked SSH permission", move |v, _| v.ready() && !observed.allows(&key));
    assert!(store.allows(&other));
    assert_eq!(rows(), [format!("SSH agent for {account}")]);
    assert!(lint::nodes(&window).is_empty());
    window.close();
}

#[test]
fn a_connection_keeps_its_destination_out_of_the_agent_tree_until_removed() {
    use std::os::unix::fs::PermissionsExt;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = RememberedAccess::open(dir.path(), "default", "budget", "local");
    let key = format!("rdp:v1:view:{}", "2".repeat(64));
    store.remember("agent:inspect", "Read Documents").unwrap();
    store.remember(&key, "lab.invalid:3389 · 2222222222222222…").unwrap();
    store.remember("rex:open:hosts", "Hosts and Ports…").unwrap();
    let window = open("Ledger (budget)", Arc::new(Host(None)), Owner::Document(1), None, store.clone());
    lint::until_drawn(&window, "the remembered connection", |v, cx| v.ready() && cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains("lab.invalid"))));
    assert!(lint::nodes(&window).is_empty());
    store.revoke(&key).unwrap();
    window.messenger().send(Msg::Reload);
    lint::until_drawn(&window, "ordinary access after the last connection is removed", |v, cx| {
        v.ready() && olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains(tr!("Read Documents"))))
    });
    let caption = tr!("Open {} in Rex", tr!("Hosts and Ports…").trim_end_matches('…').trim_end_matches("...").trim_end());
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(caption.as_str())));
    window.close();
}
