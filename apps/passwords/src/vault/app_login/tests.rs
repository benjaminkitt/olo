use super::*;
use crate::{
    test_app::{self, verified_key},
    test_dir::TestDir,
    vault::Change,
};
use olo_keychain::app_login::Purpose;
use onepassword::{Item, ItemCreateParams, ItemField};
use std::{io::Read, sync::Arc};

pub(crate) fn scope() -> Scope {
    Scope {
        owner: Owner { installation: [1; 16], epoch: 7, app_id: "test".into(), app: "Test".into() },
        hostname: "office.invalid".into(),
        port: 3389,
        user: "ana".into(),
        purpose: Purpose::RemoteDesktop { domain: "TEST".into(), certificate: [2; 32] },
    }
}

pub(crate) fn add(v: &mut Vault, title: &str, user: &str, value: &str) -> Item {
    let mut item = ItemCreateParams::new(ItemCategory::Login, v.data.vaults[0].id.clone(), title);
    item.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, user), ItemField::new("password", "password", ItemFieldType::Concealed, value)];
    v.create(&item).unwrap()
}

fn watched(v: &Vault, scope: &Scope, choice: &Choice) -> (Arc<UnixStream>, UnixStream) {
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(olo_kit::lint::DRAWN_GUARD)).unwrap();
    let server = Arc::new(server);
    v.watch_app_login(Arc::downgrade(&server), scope, std::slice::from_ref(choice));
    (server, client)
}

#[test]
fn remembered_sign_in_requires_the_same_store_item_and_destination() {
    const TEST: &str = "vault::app_login::tests::remembered_sign_in_requires_the_same_store_item_and_destination";
    let Some(_main) = test_app::start_own(TEST, [1000, 700]) else { return };
    let dir = TestDir::new("login");
    let open = |name: &str| Vault::verified(dir.join(name), &verified_key(), None).unwrap();
    let request = scope();
    let mut v = open("current");
    add(&mut v, "One", &request.account(), "fixture-a");
    let mut item = add(&mut v, "Two", &request.account(), "fixture-b");
    add(&mut v, "Different domain", "ana", "fixture-c");
    add(&mut v, "No password", &request.account(), "");
    let old = add(&mut v, "Retired", &request.account(), "fixture-d");
    v.archive(&old.vault_id, &old.id).unwrap();
    // This is the previous on-disk layout, without a grant field.
    assert!(serde_json::to_value(&v.data).unwrap().get("app_logins").is_none());
    drop(v);
    let v = open("current");
    let choices = v.app_login_choices(&request);
    assert_eq!(choices.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
    let choice = &choices[1];
    assert!(v.app_login_password(&request, choice) == Some("fixture-b"));
    assert!(v.app_login_allowed(&request).is_none());
    let id = v.allow_app_login(&request, choice).unwrap();
    // An import can contain the original identifiers, dates and revisions,
    // even an old permission. It cannot authorize that item in a new store.
    let mut imported = open("imported");
    imported.data = serde_json::from_slice(&serde_json::to_vec(&v.data).unwrap()).unwrap();
    assert!(imported.app_login_allowed(&request).is_none());
    assert!(imported.app_login_grants().is_empty());
    let local = imported.app_login_choices(&request);
    assert_eq!(local.len(), 2);
    assert_ne!(imported.allow_app_login(&request, &local[0]).unwrap(), id);
    drop(v);
    let v = open("current");
    let saved = v.app_login_allowed(&request).unwrap();
    assert!(v.app_login_password(&request, &saved) == Some("fixture-b"));
    assert_eq!(v.app_login_grants()[0].id, id);

    let mut other = request.clone();
    other.owner.installation[0] += 1;
    assert!(v.app_login_allowed(&other).is_none());
    assert!(!v.take_back_app_login(Some(&other.owner), id).unwrap());
    let mut other = request.clone();
    other.user.push('b');
    assert!(v.app_login_allowed(&other).is_none());
    let mut other = request.clone();
    other.hostname = "other.invalid".into();
    assert!(v.app_login_allowed(&other).is_none());
    let mut other = request.clone();
    other.purpose = Purpose::RemoteDesktop { domain: "TEST".into(), certificate: [3; 32] };
    assert!(v.app_login_allowed(&other).is_none());
    let mut other = request.clone();
    other.owner.epoch += 1;
    assert!(v.app_login_allowed(&other).is_none());
    let (_live, mut client) = watched(&v, &request, &saved);
    assert!(v.take_back_app_login(Some(&other.owner), id).unwrap());
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    drop(v);

    let mut v = open("current");
    assert!(v.app_login_allowed(&request).is_none());
    v.allow_app_login(&request, choice).unwrap();
    let (_live, mut client) = watched(&v, &request, choice);
    item.field_mut("password").unwrap().value = "edited".into();
    let edited = v.put(&item).unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert!(v.app_login_password(&request, choice).is_none());
    assert!(v.allow_app_login(&request, choice).is_err());
    assert!(v.app_login_grants().is_empty());
    let remember = |v: &Vault| v.allow_app_login(&request, &v.app_login_choices(&request)[1]).unwrap();
    remember(&v);
    let rev = v.entry(&edited.id).unwrap().rev;
    v.apply(vec![Change::Pushed { local_id: edited.id.clone(), rev, item: Box::new(edited.clone()), state: ItemState::Active }]).unwrap();
    assert!(v.app_login_allowed(&request).is_none());
    remember(&v);
    let mut replaced = edited;
    replaced.field_mut("password").unwrap().value = "replacement".into();
    v.apply(vec![Change::Fetched { item: Box::new(replaced), state: ItemState::Active }]).unwrap();
    assert!(v.app_login_allowed(&request).is_none());
    remember(&v);
    let chosen = v.app_login_allowed(&request).unwrap();
    let (_live, mut client) = watched(&v, &request, &chosen);
    v.delete(&item.vault_id, &item.id).unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert!(v.app_login_grants().is_empty());
    add(&mut v, &item.title, &request.account(), "new login");
    let new = v.app_login_choices(&request).into_iter().find(|c| c.title == chosen.title).unwrap();
    assert!(v.app_login_password(&request, &new) == Some("new login"));
    assert!(v.app_login_allowed(&request).is_none());
    assert!(v.app_login_password(&request, &chosen).is_none());
    assert!(v.allow_app_login(&request, &chosen).is_err());

    // A long imported password can still work for another client.
    let rdp = Scope { user: "other".into(), ..request.clone() };
    let long = "é".repeat(2048);
    add(&mut v, "Fits", &rdp.account(), &long);
    add(&mut v, "Too long", &rdp.account(), &(long + "x"));
    let db = Scope { user: rdp.account(), purpose: Purpose::Database { engine: app_login::Engine::PostgreSql, database: "notes".into() }, ..rdp.clone() };
    let choices = v.app_login_choices(&db);
    assert_eq!(choices.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Fits", "Too long"]);
    assert!(v.app_login_choices(&rdp) == choices[..1]);
    assert!(v.allow_app_login(&rdp, &choices[1]).is_err());
}
