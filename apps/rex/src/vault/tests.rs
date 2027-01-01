use super::*;
use crate::{
    hub::{HostConnState, HostRuntime},
    settings::SavedHost,
};
use olo_rex_client::{RexEndpoint, ServerStatus, SessionSummary, ssh::Verified};
use olo_secret_vault::{Grant, Key, NewItem, Scope, Secret, Source, Vault};

/// The hub holds a live private command connection. No SSH channel is opened.
#[test]
fn grants_follow_a_renamed_host_but_never_a_replacement_account_or_session() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _requests) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("studio", Default::default());
    host.control = Some(ctrl);
    host.endpoint = Some(RexEndpoint::parse_login("ssh://dev@studio", Default::default(), None).unwrap());
    host.server_status = Some(ServerStatus { instance_id: "first".into(), host_id: Some("desktop".into()), pid: 42, ..Default::default() });
    host.session_summaries = vec![SessionSummary { session_id: "1".into(), label: "work".into() }];
    host.verified_ssh = Some(Verified { hostname: "studio".into(), port: 22, user: "dev".into(), key: "key-a".into() });
    {
        let mut state = hub.state.lock().unwrap();
        state.settings.host_helper = true;
        state.settings.saved_hosts.push(SavedHost { id: host.key.clone(), label: host.label.clone(), endpoint: host.endpoint_raw.clone(), icon: None, auto_connect: false, ssh_agent_socket: None });
        state.host_order.push(host.key.clone());
        state.hosts.insert(host.key.clone(), host);
    }
    let dir = crate::test_dir::new("vault");
    let vault = Vault::new(dir.path(), "test", Key::generate().unwrap()).unwrap();
    let list = || hosts::catalog(&hub.state, &vault.snapshot().unwrap()).remove(0).row;
    let first = list();
    assert!(first.eligible());
    let cancel = AtomicBool::new(false);
    let data = vault
        .apply(0, Change::Add(vec![NewItem { name: "test".into(), source: Source::Custom, value: Secret::new(zeroize::Zeroizing::new("fixture".into())), capability: None }]), 10, &cancel)
        .unwrap();
    let id = data.items[0].id.clone();
    let session = first.sessions[0].id.clone();
    let grant = Grant { scope: Scope::Session { host: first.id.clone(), session: session.clone() }, until: Some(100) };
    vault.apply(data.revision, Change::Share { ids: vec![id.clone()], grant }, 11, &cancel).unwrap();

    {
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut("studio").unwrap();
        host.label = "new label".into();
        host.verified_ssh.as_mut().unwrap().hostname = "new.example".into();
        host.session_summaries[0].label = "different".into();
    }
    let renamed = list();
    assert_eq!(renamed.id, first.id);
    assert_eq!(renamed.sessions[0].id, session);
    assert!(vault.replica(&renamed.id, 12).unwrap().read(&session, &id, 12).is_ok());

    hub.state.lock().unwrap().hosts.get_mut("studio").unwrap().server_status.as_mut().unwrap().instance_id = "second".into();
    let recycled = list();
    assert_eq!(recycled.id, first.id);
    assert_ne!(recycled.sessions[0].id, session);
    assert!(vault.replica(&recycled.id, 13).unwrap().read(&recycled.sessions[0].id, &id, 13).is_err());

    for (user, key) in [("other", "key-a"), ("dev", "key-b")] {
        {
            let mut state = hub.state.lock().unwrap();
            let peer = state.hosts.get_mut("studio").unwrap().verified_ssh.as_mut().unwrap();
            peer.user = user.into();
            peer.key = key.into();
        }
        let changed = list();
        assert_eq!(changed.state, Delivery::Untrusted);
        assert!(!changed.eligible());
        assert!(changed.sessions.is_empty());
    }

    hub.state.lock().unwrap().hosts.get_mut("studio").unwrap().conn_state = HostConnState::Disconnected;
    assert_eq!(list().state, Delivery::Offline);
    hub.state.lock().unwrap().hosts.clear();
    assert_eq!(list().state, Delivery::Offline);
    assert_eq!(list().id, first.id);
}

#[test]
fn a_pending_revoke_uses_only_a_verified_alternate_route_to_the_same_account() {
    let hub = RexHub::test_offline(|_| {});
    let (first, _first_wire) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let (alternate, _second_wire) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let connect = |key: &str, ctrl| {
        let mut host = HostRuntime::test_connected(key, Default::default());
        host.control = Some(ctrl);
        host.endpoint_raw = format!("ssh://dev@{key}");
        host.endpoint = Some(RexEndpoint::parse_login(&host.endpoint_raw, Default::default(), None).unwrap());
        host.server_status = Some(ServerStatus { instance_id: "running".into(), host_id: Some("permanent".into()), pid: 47, ..Default::default() });
        host.verified_ssh = Some(Verified { hostname: key.into(), port: 22, user: "dev".into(), key: "trusted".into() });
        let mut state = hub.state.lock().unwrap();
        state.settings.host_helper = true;
        state.settings.saved_hosts.push(SavedHost { id: host.key.clone(), label: host.label.clone(), endpoint: host.endpoint_raw.clone(), icon: None, auto_connect: false, ssh_agent_socket: None });
        state.host_order.push(host.key.clone());
        state.hosts.insert(host.key.clone(), host);
    };
    connect("original", first);
    let dir = crate::test_dir::new("alternate");
    let vault = Vault::new(dir.path(), "test", Key::generate().unwrap()).unwrap();
    let list = || hosts::catalog(&hub.state, &vault.snapshot().unwrap());
    let original = list().remove(0).row;
    let cancel = AtomicBool::new(false);
    let data = vault
        .apply(0, Change::Add(vec![NewItem { name: "fixture".into(), source: Source::Custom, value: Secret::new(zeroize::Zeroizing::new("sample".into())), capability: None }]), 1, &cancel)
        .unwrap();
    let id = data.items[0].id.clone();
    let grant = Grant { scope: Scope::Everywhere, until: None };
    let shared = vault.apply(data.revision, Change::Share { ids: vec![id.clone()], grant: grant.clone() }, 2, &cancel).unwrap();
    assert!(vault.replica(&original.id, 2).unwrap().read("work", &id, 2).is_ok());
    vault.acknowledge(&original.id, shared.revision).unwrap();
    let empty = std::collections::HashSet::new();
    let saved = [hosts::slot("original")].into_iter().collect();
    assert!(hosts::apply_saved_membership(&vault, &vault.snapshot().unwrap(), &saved, &empty, 3, &cancel).unwrap().is_none());
    {
        let mut state = hub.state.lock().unwrap();
        state.hosts.remove("original");
        state.settings.saved_hosts.clear();
    }
    let removed = hosts::apply_saved_membership(&vault, &vault.snapshot().unwrap(), &empty, &empty, 3, &cancel).unwrap().unwrap();
    assert!(removed.items[0].grants.iter().any(|g| g.scope == Scope::Everywhere));
    assert!(!removed.hosts[0].permitted);
    assert!(matches!(vault.apply(shared.revision, Change::Share { ids: vec![id.clone()], grant }, 4, &cancel), Err(olo_secret_vault::Error::Conflict)));
    assert_ne!(removed.hosts[0].acknowledged, Some(removed.revision));
    assert_eq!(list()[0].row.state, Delivery::Offline);
    connect("replacement", alternate);
    let aliased = list();
    assert_eq!(aliased.len(), 1);
    assert_eq!(aliased[0].row.id, original.id);
    assert!(aliased[0].row.paused && !aliased[0].row.can_resume && !aliased[0].row.eligible());
    assert!(vault.replica(&aliased[0].row.id, 4).unwrap().read("work", &id, 4).is_err());
    let alias = hosts::slot("replacement");
    vault.add_alias(removed.revision, &original.id, &alias).unwrap();
    // The original pin now receives its copy through the replacement.
    // Only that saved route can supply a name for the encrypted history.
    let acknowledge = |revision, endpoint: &str, label: &str| {
        let mut desktop = olo_protocol::RexSettings::default();
        desktop.hosts.push(olo_protocol::RexHost { id: "replacement".into(), label: label.into(), endpoint: endpoint.into(), ..Default::default() });
        let name = hosts::Saved::read(&desktop).label(aliased[0].pin.as_ref().unwrap(), &hub.state);
        vault.acknowledge_with_label(&original.id, revision, name.as_deref()).unwrap();
        vault.snapshot().unwrap()
    };
    assert_eq!(acknowledge(removed.revision, "ssh://dev@replacement", "Shore").hosts[0].last_label(), Some("Shore"));
    let current = list();
    assert!(current[0].row.paused && current[0].row.can_resume);
    assert!(!current[0].row.eligible());
    let resumed = vault.apply(removed.revision, Change::SetHosts { ids: vec![original.id.clone()], permitted: true }, 5, &cancel).unwrap();
    let saved = [alias].into_iter().collect();
    assert!(hosts::apply_saved_membership(&vault, &resumed, &saved, &empty, 6, &cancel).unwrap().is_none());
    assert!(vault.replica(&original.id, 6).unwrap().read("work", &id, 6).is_ok());
    // The desktop already points to a new address while the old connection
    // finishes the upload. Keep its last confirmed name.
    assert_eq!(acknowledge(resumed.revision, "ssh://dev@elsewhere", "Elsewhere").hosts[0].last_label(), Some("Shore"));
    hub.state.lock().unwrap().hosts.get_mut("replacement").unwrap().verified_ssh.as_mut().unwrap().user = "another".into();
    let split = list();
    assert_eq!(split.len(), 1);
    assert_eq!(split[0].row.state, Delivery::Untrusted);
    assert!(split.iter().all(|d| d.row.id != original.id || !d.row.eligible()));
}

#[test]
fn another_window_revoking_picker_access_stops_pending_links() {
    use olo_kit::app_access::RememberedAccess;
    use std::{io::Read, os::unix::net::UnixStream, time::Duration};
    let dir = crate::test_dir::new("link-review");
    let open = || RememberedAccess::open(dir.path(), "main", "rex", "olo");
    let first = open();
    let other = open();
    let key = "passwords:link-selected";
    first.remember(key, "Link the Passwords fields I select").unwrap();
    let picker = permission::Picker::new(first, "rex/test".into(), false);
    let stamp = picker.stamp();
    assert!(stamp.allowed);
    let (outgoing, mut service) = UnixStream::pair().unwrap();
    service.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let request = Arc::new(Cancel { socket: Mutex::new(Some(outgoing)), ..Default::default() });
    picker.register(stamp, &request).unwrap();
    other.revoke("activity:live").unwrap();
    picker.cancel_stale();
    assert!(request.check().is_ok());
    other.revoke(key).unwrap();
    picker.cancel_stale();
    let mut byte = [0];
    assert_eq!(service.read(&mut byte).unwrap(), 0);

    // Even a reply that was already in the queue cannot add the entry.
    let vault = Vault::new(dir.path(), "rex/test", Key::generate().unwrap()).unwrap();
    let result = picker.commit(stamp, None, &request, || {
        vault.apply(
            0,
            Change::Add(vec![NewItem { name: "Selected".into(), source: Source::Custom, value: Secret::new(zeroize::Zeroizing::new("synthetic".into())), capability: None }]),
            1,
            &request.stopped,
        )?;
        Ok(())
    });
    assert_eq!(result, Err(Failure::Vault(olo_secret_vault::Error::Conflict)));
    assert!(vault.snapshot().unwrap().items.is_empty());
}

impl Host {
    pub(crate) fn offline_for_test() -> Self {
        Self {
            id: "studio".into(),
            name: HostName::Named("Studio".into()),
            sessions: Vec::new(),
            state: Delivery::Offline,
            pending: true,
            expires: None,
            protected: None,
            paused: false,
            recovering: false,
            can_pause: true,
            can_resume: false,
            slots: Vec::new(),
            tracked: true,
        }
    }
}
