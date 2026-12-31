use super::*;
use crate::vault::tests::login;
use onepassword::{ItemCreateParams, ItemField};

fn entries(v: &Vault, query: &Query, confirmed: bool) -> (Vec<Record>, Vec<Field>) {
    let mut response = v.rex_reply(query, confirmed.then_some(false));
    let Response::Vault { reply: Reply::Entries { records, removed, .. } } = &mut response else { panic!("no vault reply") };
    (std::mem::take(records), std::mem::take(removed))
}

#[test]
fn a_custom_field_cannot_take_a_notes_approval_or_disrupt_another_link() {
    let dir = crate::test_dir::TestDir::new("notes");
    let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let mut params = ItemCreateParams::new(ItemCategory::SecureNote, v.data.vaults[0].id.clone(), "Work");
    params.notes = Some("original".into());
    let mut note = v.create(&params).unwrap();
    let other = login(&mut v, "Other");
    let owner = "rex/desktop".to_owned();
    let Response::Vault { reply: Reply::Choices(ref selected) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    let (linked, _) = entries(&v, &Query::Link { owner: owner.clone(), app: "rex".into(), scope: None, proof: None, selected: selected.clone() }, true);
    assert_eq!(linked.len(), 2);
    let refresh = Query::Refresh { owner, approved: linked.iter().map(|r| r.approved.clone()).collect() };
    note.notes.clear();
    note.fields.push(ItemField::new("notes", "Other value", ItemFieldType::Concealed, "unapproved"));
    v.put(&note).unwrap();
    let (records, removed) = entries(&v, &refresh, false);
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].item, note.id);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].approved.id.item, other.id);

    note.fields.push(ItemField::new("notes", "Duplicate", ItemFieldType::Concealed, "unapproved too"));
    v.put(&note).unwrap();
    let Response::Vault { reply: Reply::Choices(ref choices) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].id.item, other.id);
    assert_eq!(entries(&v, &refresh, false).0.len(), 1);
}

#[test]
fn a_link_requires_approval_and_follows_only_the_chosen_fields_across_restart() {
    let dir = crate::test_dir::TestDir::new("link");
    let open = || Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let mut v = open();
    let mut first = login(&mut v, "Alpha");
    let second = login(&mut v, "Beta");
    let third = login(&mut v, "Other");
    let Response::Vault { reply: Reply::Choices(ref choices) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    assert_eq!(choices.len(), 3);
    assert!(!serde_json::to_string(choices).unwrap().contains(first.password().unwrap()));
    let owner = "rex/test".to_owned();
    let query = Query::Link { owner: owner.clone(), app: "rex".into(), scope: None, proof: None, selected: choices[..2].to_vec() };
    assert!(matches!(v.rex_reply(&query, None), Response::Declined));
    let (records, removed) = entries(&v, &query, true);
    assert!(removed.is_empty());
    assert_eq!(records.len(), 2);
    assert!(!format!("{records:?}").contains(first.password().unwrap()));
    assert!(!format!("{records:?}").contains(&records[0].approved.token));
    let approved: Vec<_> = records.iter().map(|record| record.approved.clone()).collect();
    let mut other = approved.clone();
    other[0].id.item = third.id;
    assert!(matches!(v.rex_reply(&Query::Refresh { owner: owner.clone(), approved: other }, None), Response::Declined));
    assert!(matches!(v.rex_reply(&Query::Refresh { owner: "app/test".into(), approved: approved.clone() }, None), Response::Declined));

    first.title = "Renamed".into();
    first.field_mut("password").unwrap().value = "replacement".into();
    v.put(&first).unwrap();
    v.delete(&second.vault_id, &second.id).unwrap();
    login(&mut v, "Beta");
    drop(v);
    let v = open();
    assert!(matches!(v.rex_reply(&query, Some(false)), Response::Declined));
    let (records, removed) = entries(&v, &Query::Refresh { owner, approved }, false);
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].item, second.id);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].name, "Renamed");
    assert!(records[0].value == "replacement");
}

#[test]
fn a_remembered_picker_requires_this_installation_and_each_selected_field() {
    use olo_keychain::rex::LinkScope;
    let dir = crate::test_dir::TestDir::new("remember-picker");
    let open = || Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let mut v = open();
    login(&mut v, "One");
    login(&mut v, "Two");
    let scope = LinkScope { installation: [1; 16], epoch: 4 };

    let request = |scope, selected, proof| Query::Link { owner: "rex/test".into(), app: "rex".into(), scope: Some(scope), selected, proof };
    let Response::Vault { reply: Reply::Choices(ref choices) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    let first = request(scope, vec![choices[0].clone()], None);
    let Response::Vault { reply: Reply::Entries { receipt: None, .. } } = v.rex_reply(&first, Some(false)) else { panic!("single approval must not authorize the picker") };
    let Response::Vault { reply: Reply::Entries { receipt: Some(ref token), .. } } = v.rex_reply(&first, Some(true)) else { panic!("no picker receipt") };
    let chosen = choices[1].clone();
    let pick = |scope, owner: &str, app: &str| Query::Approved { owner: owner.into(), app: app.into(), scope, receipt: token.clone(), selected: vec![chosen.clone()] };
    drop(v);
    let mut v = open();
    let private = Vault::open_at(dir.join("other.vault"), Some(&dir.join("other-key"))).unwrap();
    assert!(matches!(private.rex_reply(&pick(scope, "rex/test", "rex"), None), Response::Vault { reply: Reply::Expired }));
    let other = LinkScope { installation: [2; 16], ..scope };
    let revoked = LinkScope { epoch: 5, ..scope };
    for query in [pick(other, "rex/test", "rex"), pick(revoked, "rex/test", "rex"), pick(scope, "rex/elsewhere", "rex"), pick(scope, "rex/test", "other")] {
        assert!(matches!(v.rex_reply(&query, None), Response::Vault { reply: Reply::Expired }));
    }
    let Response::Vault { reply: Reply::Selected(ref proof) } = v.rex_reply(&pick(scope, "rex/test", "rex"), None) else { panic!("no selection approval") };
    let selected = |scope, items| request(scope, items, Some(proof.clone()));
    assert!(!format!("{proof:?}").contains(&proof.0));
    for query in [selected(scope, vec![choices[0].clone()]), selected(scope, choices.clone()), selected(revoked, vec![chosen.clone()]), selected(other, vec![chosen.clone()])] {
        assert!(matches!(v.rex_reply(&query, None), Response::Declined));
    }
    let exact = selected(scope, vec![chosen.clone()]);
    let (records, _) = entries(&v, &exact, false);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].approved.id, chosen.id);
    assert!(matches!(v.rex_reply(&exact, None), Response::Declined));
    let refresh = Query::Refresh { owner: "rex/test".into(), approved: vec![records[0].approved.clone()] };
    assert_eq!(entries(&v, &refresh, false).0.len(), 1);
    v.data.vault_account.insert(chosen.id.vault.clone(), "another-account".into());
    assert!(matches!(v.rex_reply(&pick(scope, "rex/test", "rex"), None), Response::Declined));
    assert!(matches!(v.rex_reply(&selected(scope, vec![chosen]), None), Response::Declined));
    assert_eq!(entries(&v, &refresh, false).1.len(), 1);
}

#[test]
fn a_replacement_login_cannot_inherit_a_link_or_a_pending_selection() {
    use crate::vault::Change;
    use olo_keychain::rex::LinkScope;

    let dir = crate::test_dir::TestDir::new("reused-login");
    let open = || Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let mut v = open();
    let mut item = login(&mut v, "Work");
    let rev = v.entry(&item.id).unwrap().rev;
    item.version = 1;
    v.apply(vec![Change::Pushed { local_id: item.id.clone(), rev, item: Box::new(item.clone()), state: ItemState::Active }]).unwrap();

    let scope = LinkScope { installation: [1; 16], epoch: 1 };
    let owner = "rex/test".to_owned();
    let Response::Vault { reply: Reply::Choices(ref selected) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    let link = |proof| Query::Link { owner: owner.clone(), app: "rex".into(), scope: Some(scope), selected: selected.clone(), proof };
    let Response::Vault { reply: Reply::Entries { ref records, receipt: Some(ref receipt), .. } } = v.rex_reply(&link(None), Some(true)) else { panic!("no link") };
    let refresh = Query::Refresh { owner: owner.clone(), approved: vec![records[0].approved.clone()] };
    let pick = Query::Approved { owner: owner.clone(), app: "rex".into(), scope, receipt: receipt.clone(), selected: selected.clone() };
    let Response::Vault { reply: Reply::Selected(ref proof) } = v.rex_reply(&pick, None) else { panic!("no selection") };

    // The name, username, vault and field still look identical in the picker.
    item.created_at += chrono::Duration::seconds(30);
    item.updated_at = item.created_at;
    item.version += 1;
    item.field_mut("password").unwrap().value = "different".into();
    v.apply(vec![Change::Fetched { item: Box::new(item), state: ItemState::Active }]).unwrap();
    assert!(matches!(v.rex_reply(&pick, None), Response::Declined));
    assert!(matches!(v.rex_reply(&link(Some(proof.clone())), None), Response::Declined));
    assert!(matches!(v.rex_reply(&link(None), Some(false)), Response::Declined));

    drop(v);
    let v = open();
    let (records, removed) = entries(&v, &refresh, false);
    assert!(records.is_empty());
    assert_eq!(removed, [selected[0].id.clone()]);
    let Response::Vault { reply: Reply::Choices(ref current) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].name, selected[0].name);
    assert_ne!(current[0].id, selected[0].id);
}

fn ssh(v: &Vault, query: &app_ssh::Query, confirmed: Option<bool>) -> Response {
    v.app_ssh_reply(query, confirmed, |_, _| panic!("unexpected weak key warning"))
}

fn ssh_scope() -> app_ssh::Scope {
    app_ssh::Scope {
        installation: [1; 16],
        epoch: 4,
        app_id: "sample-app".into(),
        app: "Sample App".into(),
        host_id: "host-1".into(),
        hostname: "build.example".into(),
        port: 22,
        user: "jo".into(),
        host_key: [2; 32],
    }
}

fn ssh_grant(v: &Vault, remember: bool) -> app_ssh::Ticket {
    let scope = ssh_scope();
    let connection = [3; 16];
    let query = app_ssh::Query::Authorize { scope: scope.clone(), connection };
    let answer = ssh(v, &query, Some(remember));
    let Response::AppSsh { reply: app_ssh::Reply::Granted { proof, remember: granted } } = &answer else { panic!("no SSH approval") };
    assert_eq!(*granted, remember);
    app_ssh::Ticket { scope, connection, proof: proof.clone(), remember }
}

#[test]
fn ssh_approval_only_follows_the_verified_account_and_app_across_reconnects() {
    use app_ssh::{Query as Request, Reply as Answer, Scope, Ticket};

    let dir = crate::test_dir::TestDir::new("ssh-approval");
    let open = || Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let mut v = open();
    let scope = ssh_scope();
    let request = |connection| Request::Authorize { scope: scope.clone(), connection };
    assert!(matches!(ssh(&v, &request([3; 16]), None), Response::Declined));
    assert!(matches!(ssh(&v, &request([0; 16]), Some(true)), Response::Declined));

    let check = |ticket: &Ticket| Request::Check { ticket: ticket.clone() };
    let once = ssh_grant(&v, false);
    assert!(matches!(ssh(&v, &check(&once), None), Response::AppSsh { reply: Answer::Valid }));
    let mut reconnected = once.clone();
    reconnected.connection = [4; 16];
    assert!(matches!(ssh(&v, &check(&reconnected), None), Response::Declined));
    let mut promoted = once;
    promoted.remember = true;
    assert!(matches!(ssh(&v, &check(&promoted), None), Response::Declined));

    // A remembered field picker cannot authorize the SSH agent.
    login(&mut v, "Example");
    let Response::Vault { reply: Reply::Choices(ref selected) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
    let picker = Query::Link {
        owner: scope.app_id.clone(),
        app: scope.app.clone(),
        scope: Some(olo_keychain::rex::LinkScope { installation: scope.installation, epoch: scope.epoch }),
        selected: selected.clone(),
        proof: None,
    };
    let Response::Vault { reply: Reply::Entries { receipt: Some(ref receipt), .. } } = v.rex_reply(&picker, Some(true)) else { panic!("no picker approval") };
    promoted.proof = receipt.clone();
    assert!(matches!(ssh(&v, &check(&promoted), None), Response::Declined));

    let mut saved = ssh_grant(&v, true);
    drop(v);
    let v = open();
    saved.connection = [5; 16];
    assert!(matches!(ssh(&v, &check(&saved), None), Response::AppSsh { reply: Answer::Valid }));
    let other = Vault::open_at(dir.join("other.vault"), Some(&dir.join("other-key"))).unwrap();
    assert!(matches!(ssh(&other, &check(&saved), None), Response::Declined));
    for changed in [
        Scope { installation: [9; 16], ..scope.clone() },
        Scope { epoch: 5, ..scope.clone() },
        Scope { app_id: "other-app".into(), ..scope.clone() },
        Scope { app: "Other App".into(), ..scope.clone() },
        Scope { host_id: "host-2".into(), ..scope.clone() },
        Scope { hostname: "other.example".into(), ..scope.clone() },
        Scope { port: 2222, ..scope.clone() },
        Scope { user: "sam".into(), ..scope.clone() },
        Scope { host_key: [9; 32], ..scope },
    ] {
        let mut altered = saved.clone();
        altered.scope = changed;
        assert!(check(&altered).valid());
        assert!(matches!(ssh(&v, &check(&altered), None), Response::Declined));
    }
}

#[test]
fn ssh_checks_the_ticket_and_current_key_for_every_agent_request() {
    use app_ssh::Query as Request;
    use base64::engine::general_purpose::STANDARD;
    use ssh_key::private::{Ed25519Keypair, KeypairData};

    let dir = crate::test_dir::TestDir::new("ssh-dispatch");
    let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
    let key = ssh_key::PrivateKey::new(KeypairData::Ed25519(Ed25519Keypair::from_seed(&[7; 32])), "test").unwrap();
    let mut item = ItemCreateParams::new(ItemCategory::SshKey, v.data.vaults[0].id.clone(), "Test key");
    item.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, key.to_openssh(ssh_key::LineEnding::LF).unwrap().as_str())];
    let item = v.create(&item).unwrap();

    let ticket = ssh_grant(&v, false);
    let keys = Request::Keys { ticket: ticket.clone() };
    let Response::SshKeys { ref keys } = ssh(&v, &keys, None) else { panic!("no SSH identities") };
    let [public] = keys.as_slice() else { panic!("expected one SSH identity") };
    assert!(STANDARD.decode(&public.key).unwrap() == olo_ssh_sign::public_blob(&key).unwrap());
    let message = b"synthetic agent request";
    let sign = |ticket| Request::Sign { ticket, key: public.key.clone(), data: STANDARD.encode(message), flags: 0 };
    let Response::SshSignature { ref signature } = ssh(&v, &sign(ticket.clone()), None) else { panic!("no signature") };
    let bytes = STANDARD.decode(signature).unwrap();
    let sig = ssh_key::Signature::try_from(bytes.as_slice()).unwrap();
    signature::Verifier::verify(key.public_key().key_data(), message, &sig).unwrap();

    let mut revoked = ticket.clone();
    revoked.scope.epoch += 1;
    for request in [Request::Keys { ticket: revoked.clone() }, sign(revoked)] {
        assert!(matches!(ssh(&v, &request, None), Response::Declined));
        assert!(matches!(ssh(&v, &request, Some(true)), Response::Declined));
    }
    v.archive(&item.vault_id, &item.id).unwrap();
    assert!(matches!(ssh(&v, &Request::Keys { ticket: ticket.clone() }, None), Response::SshKeys { ref keys } if keys.is_empty()));
    assert!(matches!(ssh(&v, &sign(ticket), None), Response::Error { .. }));
}
