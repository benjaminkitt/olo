use super::*;
use crate::vault::Password;

#[test]
fn translating_this_computer_keeps_a_sharing_review_valid_but_renaming_a_session_retires_it() {
    use crate::hub::HostRuntime;
    use olo_rex_client::{RexEndpoint, ServerStatus, SessionSummary};
    let hub = crate::hub::RexHub::test_offline(|_| {});
    let (control, _requests) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut local = HostRuntime::test_connected("local", Default::default());
    local.is_local = true;
    local.label = "This computer".to_owned();
    local.control = Some(control);
    local.endpoint = Some(RexEndpoint::Unix("/private/test-rex.sock".into()));
    local.server_status = Some(ServerStatus { instance_id: "first".into(), host_id: Some("desktop".into()), pid: 42, ..Default::default() });
    local.session_summaries = vec![SessionSummary { session_id: "1".into(), label: "Studio".into() }];
    {
        let mut state = hub.state.lock().unwrap();
        state.host_order.push(local.key.clone());
        state.hosts.insert(local.key.clone(), local);
    }
    let dir = crate::test_dir::new("labels");
    let (client, mut worker, mut events) = channel(dir.path().to_owned(), "rex".into(), (*hub.rt).clone(), Some(hub.state.clone()), Default::default());
    worker.locked.store(false, Ordering::Release);
    worker.status.locked = false;
    worker.saved = Some(hosts::Saved::read(&Default::default()));
    let public = client.subscribe();
    worker.handle(events.try_recv().unwrap());
    let before = public.borrow().clone();
    assert!(before.hosts[0].eligible());
    hub.state.lock().unwrap().set_local_host_label("Dieser Computer");
    worker.handle(Event::Hosts);
    assert_eq!(before.revision, public.borrow().revision);
    hub.state.lock().unwrap().hosts.get_mut("local").unwrap().session_summaries[0].label = "Shared".into();
    worker.handle(Event::Hosts);
    let after = public.borrow();
    assert_ne!(before.revision, after.revision);
    assert_eq!(after.hosts[0].sessions[0].name, "Shared");
}

#[test]
fn a_draft_follows_unrelated_changes_but_never_overwrites_another_edit() {
    use olo_secret_vault::{NewItem, Secret, Update};
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let dir = crate::test_dir::new("drafts");
    let (client, mut worker, mut events) = channel(dir.path().to_owned(), "installed/example".into(), rt.handle().clone(), None, Default::default());
    let vault = Vault::new(dir.path(), &worker.owner, Key::generate().unwrap()).unwrap();
    worker.open = Some(Open { vault, host_root: Key::generate().unwrap() });
    worker.locked.store(false, Ordering::Release);
    worker.load(false).unwrap();
    let status = client.subscribe();
    worker.handle(events.try_recv().unwrap());
    let mut save = |worker: &mut Worker, base: &Status, change| {
        let job = client.submit(base.revision, Action::SaveDraft { lock_epoch: base.lock_epoch, stored_revision: base.stored_revision, change });
        worker.handle(events.try_recv().unwrap());
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), job.finished()).await.unwrap() })
    };
    let secret = |text: &str| Secret::new(Zeroizing::new(text.to_owned()));
    let add = |name: &str| Change::Add(vec![NewItem { name: name.into(), source: Source::Custom, value: secret("fixture"), capability: None }]);
    let first = status.borrow().clone();
    worker.handle(Event::Expiry);
    save(&mut worker, &first, add("One")).unwrap();
    let opened = status.borrow().clone();
    let update = |name: Option<&str>, value: Option<&str>| Change::Update(vec![Update { id: opened.items[0].id.clone(), name: name.map(str::to_owned), value: value.map(secret) }]);
    save(&mut worker, &opened, add("Two")).unwrap();
    save(&mut worker, &opened, update(Some("Renamed"), None)).unwrap();
    let other = status.borrow().clone();
    assert_eq!(other.items[0].name, "Renamed");
    // Two windows both see the same name. Only the first saved value wins.
    save(&mut worker, &other, update(None, Some("first"))).unwrap();
    let revision = status.borrow().stored_revision;
    assert_eq!(save(&mut worker, &other, update(None, Some("second"))), Err(Failure::DraftChanged));
    assert_eq!(status.borrow().stored_revision, revision);
    save(&mut worker, &other, add("Private copy")).unwrap();
    assert_eq!(status.borrow().items.len(), 3);
    assert!(status.borrow().items[2].grants.is_empty());
    worker.handle(Event::Lock);
    assert_eq!(save(&mut worker, &other, add("Stale")), Err(Failure::Locked));
    assert!(status.borrow().items.is_empty());
}

// Drive the service queue directly. Never start the desktop watchers or
// make a request to Passwords or the keyring.
#[test]
fn closing_a_previous_picker_keeps_the_replacement_list_available() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let dir = crate::test_dir::new("picker-owner");
    let access = olo_kit::app_access::RememberedAccess::open(dir.path(), "main", "example", "olo");
    access.remember("passwords:link-selected", "Link the Passwords fields I select").unwrap();
    let (client, mut worker, mut events) = channel(dir.path().to_owned(), "installed/example".into(), rt.handle().clone(), None, access);
    let visible = client.subscribe();
    worker.locked.store(false, Ordering::Release);
    worker.status.locked = false;
    worker.handle(events.try_recv().unwrap());

    // Two windows can have the same installation, permissions and rows.
    // A watch subscriber can miss the empty list between requests.
    let old = PickerId::default();
    let current = PickerId::default();
    for request in [&old, &current] {
        worker.clear_choices();
        let stamp = worker.picker.stamp();
        worker.selected = Some(stamp);
        worker.status.picker_id = Some(request.clone());
        worker.status.link_allowed = stamp.allowed;
        worker.status.passwords = Some(vec![Password { id: "row".into(), name: "Fixture".into(), username: String::new(), vault: "Work".into() }]);
        worker.bump();
        worker.report();
    }
    let mut retired = visible.borrow().clone();
    retired.restrict_picker(Some(&old));
    assert!(retired.passwords.is_none() && !retired.link_allowed);
    let snapshot = visible.borrow().clone();
    assert!(snapshot.link_allowed && snapshot.passwords.as_ref().is_some_and(|rows| rows.len() == 1));
    client.dismiss_passwords(old.clone());
    worker.handle(events.try_recv().unwrap());
    assert_eq!(*visible.borrow(), snapshot);

    // A stale import must not consume the current choices or report an
    // error to the other window. No fields are sent outside this test.
    let stale = client.submit(snapshot.revision, Action::Import(old, vec![]));
    worker.handle(events.try_recv().unwrap());
    let result = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), stale.finished()).await.unwrap() });
    assert_eq!(result, Err(Failure::Vault(Error::Conflict)));
    assert_eq!(*visible.borrow(), snapshot);

    // Expiration changes the snapshot revision without transferring ownership.
    worker.handle(Event::Expiry);
    assert_ne!(visible.borrow().revision, snapshot.revision);
    client.dismiss_passwords(current);
    worker.handle(events.try_recv().unwrap());
    let status = visible.borrow();
    assert!(status.passwords.is_none() && !status.link_allowed);
}
