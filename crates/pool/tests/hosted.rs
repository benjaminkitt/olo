//! Each computer's pool its own (`gateway::hosted`, `host`): a sign-in
//! moved from one pool to another by hand (Sync from Desktop), against a
//! provider that gives a new refresh token at every renewal and refuses
//! one used twice; and a pool shown and managed over its control socket,
//! as Olo Rex Client does a host's. Never a real account or service.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::io::{BufRead as _, Write as _};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use olo_sync::Mutex;
use olo_token_pool::{
    gateway::{Shared, Took},
    host::{self, Ask, View},
    model::{Account, Credential, Provider, now},
    store::{Saved, Store},
    upstream::Upstreams,
};
use serde_json::{Value, json};

/// A provider's renewals: each refresh token good once, each access
/// token an hour.
async fn provider(renewals: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    let used: Arc<Mutex<std::collections::HashSet<String>>> = Default::default();
    let app = Router::new().route(
        "/oauth",
        post(move |body: axum::Json<serde_json::Value>| {
            let (renewals, used) = (renewals.clone(), used.clone());
            async move {
                let token = body["refresh_token"].as_str().unwrap_or("").to_owned();
                renewals.lock().unwrap().push(token.clone());
                if !used.lock().unwrap().insert(token.clone()) {
                    return Response::builder().status(400).body(Body::from(r#"{"error":"invalid_grant"}"#)).unwrap();
                }
                Response::builder().body(Body::from(json!({"access_token": format!("fresh-{token}"), "refresh_token": format!("{token}+"), "expires_in": 3600}).to_string())).unwrap()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    at
}

/// An account signed in as `email` with refresh token `refresh`, its
/// access token due a renewal, of the sign-in numbered `login`.
fn account(saved: &mut Saved, id: &str, email: &str, refresh: &str, login: i64) {
    let mut a = Account::new(id.into(), email.split('@').next().unwrap().into(), Provider::Claude);
    a.email = Some(email.into());
    a.login = login;
    saved.accounts.push(a);
    saved.credentials.insert(id.into(), Credential { access: format!("access-{refresh}"), refresh: Some(refresh.into()), expires_at: Some(now() + 30), account_id: None });
}

fn pool(url: &str, saved: Saved) -> Arc<Shared> {
    let s = Shared::new(saved, None, Upstreams::fake(url), || {});
    s.set_runtime(tokio::runtime::Handle::current());
    s
}

fn sign_in(of: &Shared, id: &str) -> (String, Option<String>, Option<String>) {
    let p = of.pool.lock().unwrap();
    let c = &p.saved.credentials[id];
    (c.access.clone(), c.refresh.clone(), p.account(id).and_then(|a| a.kept_on.clone()))
}

fn take(pool: &Arc<Shared>, given: Vec<olo_token_pool::gateway::Synced>) -> Vec<olo_token_pool::gateway::Taken> {
    tokio::task::block_in_place(|| pool.take(given, "desk")).unwrap()
}

/// A host's pool from the build before, updated to this one (Ben,
/// 2026-12-01: "the accounts already on a rex host should stay on it"):
/// the accounts it keeps are still its own, served and renewed by it with
/// no desktop anywhere, and what it kept of sharing with one (waiting on a
/// desktop to claim its resets, an account held for another host) is gone.
/// One whose sign-in a desktop kept and lent it a token at a time says
/// where it is, is never served on a token nobody renews now, and is the
/// host's own again once it is signed in there. (The vault's own format is
/// the build before's, unchanged: `model.rs`, `store.rs`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_hosts_accounts_stay_its_own_across_the_update() {
    use olo_token_pool::gateway::SignedInAs;
    let renewals: Arc<Mutex<Vec<String>>> = Default::default();
    let url = format!("http://{}", provider(renewals.clone()).await);
    let mut saved = Saved::default();
    account(&mut saved, "kept", "work@example.com", "r1", 7);
    account(&mut saved, "lent", "side@example.com", "unused", 3);
    saved.legacy_desktop_claims = true;
    saved.accounts[0].kept_for = Some(("nas".into(), now()));
    saved.accounts[0].reauth_pending_host = Some("desk".into());
    saved.accounts[1].kept_on = Some("desk".into());
    saved.credentials.get_mut("lent").unwrap().refresh = None;
    // (Through its saved form, as the vault holds it.)
    let saved: Saved = serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
    let there = pool(&url, saved);
    there.set_hosted();

    assert!(there.serves(Provider::Claude), "the host's own account no longer served after the update");
    assert_eq!(there.renewed("kept", Provider::Claude).await.unwrap().access, "fresh-r1");
    assert_eq!(sign_in(&there, "kept"), ("fresh-r1".to_owned(), Some("r1+".to_owned()), None));
    assert_eq!(*renewals.lock().unwrap(), ["r1"]);
    {
        let p = there.pool.lock().unwrap();
        assert!(!p.saved.legacy_desktop_claims, "still waiting on a desktop to claim its resets");
        let kept = p.account("kept").unwrap();
        assert_eq!((kept.kept_for.clone(), kept.reauth_pending_host.clone(), kept.signed_out.clone()), (None, None, None));
    }
    let view = there.view(false);
    assert_eq!(view.accounts.len(), 2, "an account lost in the update");
    assert!(view.sign_ins["kept"].renewable);
    // The desktop's: said where it is, not served, not renewed.
    assert_eq!(view.accounts.iter().find(|a| a.id == "lent").unwrap().kept_on.as_deref(), Some("desk"));
    assert!(there.renewed("lent", Provider::Claude).await.is_err());
    // Signed in on the host itself: its own, with nothing left waiting on
    // the desktop.
    let mut new = Account::new("new".into(), "new".into(), Provider::Claude);
    new.email = Some("side@example.com".into());
    let credential = Credential { access: "access-r9".into(), refresh: Some("r9".into()), expires_at: Some(now() + 30), account_id: None };
    there.take_sign_in(Some("lent"), new, credential, SignedInAs { email: Some("side@example.com".into()), plan: None, org: None, separate: false }, |_| true).unwrap().unwrap();
    {
        let p = there.pool.lock().unwrap();
        let lent = p.account("lent").unwrap();
        assert_eq!((lent.kept_on.clone(), lent.reauth_pending_host.clone()), (None, None));
    }
    // (In the vault first: a sign-in only memory has isn't lent.)
    tokio::task::block_in_place(|| there.keep(Duration::from_secs(5))).ok();
    assert_eq!(there.renewed("lent", Provider::Claude).await.unwrap().access, "fresh-r9");
    assert_eq!(*renewals.lock().unwrap(), ["r1", "r9"]);
}

/// Sign In Again for one account, with the client signed in as another:
/// refused, and the account asked for keeps its own sign-in. (Taken, the
/// row would show one account while it spent another's quota; and with
/// the other account in the pool too, two rows would renew one sign-in,
/// which the provider ends.)
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_read_for_one_account_is_never_written_over_another() {
    use olo_token_pool::gateway::SignedInAs;
    let mut saved = Saved::default();
    account(&mut saved, "a", "ann@example.com", "r-ann", 1);
    account(&mut saved, "b", "bob@example.com", "r-bob", 1);
    let pool = pool("http://127.0.0.1:9", saved);
    let read = |email: &str, refresh: &str| {
        let mut new = Account::new("new".into(), "new".into(), Provider::Claude);
        new.email = Some(email.into());
        let credential = Credential { access: format!("access-{refresh}"), refresh: Some(refresh.into()), expires_at: Some(now() + 3600), account_id: None };
        (new, credential, SignedInAs { email: Some(email.into()), plan: None, org: None, separate: false })
    };
    // Bob's sign-in, for Ann's row: Bob is in the pool.
    let (new, credential, said) = read("bob@example.com", "r-bob-2");
    let why = pool.take_sign_in(Some("a"), new, credential, said, |_| true).unwrap_err();
    assert!(why.contains("bob@example.com") && why.contains("ann@example.com") && why.contains("bob"), "{why}");
    // A stranger's, for Ann's row.
    let (new, credential, said) = read("eve@example.com", "r-eve");
    let why = pool.take_sign_in(Some("a"), new, credential, said, |_| true).unwrap_err();
    assert!(why.contains("eve@example.com") && why.contains("Add Account"), "{why}");
    assert_eq!(sign_in(&pool, "a").1.as_deref(), Some("r-ann"));
    assert_eq!(sign_in(&pool, "b").1.as_deref(), Some("r-bob"));
    assert_eq!(pool.pool.lock().unwrap().saved.accounts.len(), 2);
    // Ann's own (her address as the provider cases it): taken.
    let (new, credential, said) = read("Ann@Example.com", "r-ann-2");
    assert!(pool.take_sign_in(Some("a"), new, credential, said, |_| true).unwrap().is_some());
    assert_eq!(sign_in(&pool, "a").1.as_deref(), Some("r-ann-2"));
}

/// A sign-in synced to a host is the host's from then on: the desktop,
/// which gave it, never uses or renews it again (two pools renewing one
/// sign-in spend its refresh token twice, and the provider ends it), and
/// says where it went; the host renews it. Synced again, as the desktop
/// still has it, the host keeps the one it renewed since.
#[tokio::test(flavor = "multi_thread")]
async fn a_synced_sign_in_is_renewed_by_the_pool_it_went_to_and_no_other() {
    let renewals: Arc<Mutex<Vec<String>>> = Default::default();
    let url = format!("http://{}", provider(renewals.clone()).await);
    let mut saved = Saved::default();
    account(&mut saved, "a", "work@example.com", "r1", 7);
    let (desk, there) = (pool(&url, saved), pool(&url, Saved::default()));
    assert!(desk.serves(Provider::Claude));

    let given = desk.give(&["a".to_owned()], "build").await.unwrap();
    assert_eq!((given.len(), given[0].email.as_deref(), given[0].login), (1, Some("work@example.com"), 7));
    // Here: marked, never chosen for a request, never renewed.
    assert_eq!(sign_in(&desk, "a").2.as_deref(), Some("build"));
    assert!(!desk.serves(Provider::Claude), "an account given away still served here");
    assert!(desk.renewed("a", Provider::Claude).await.is_err(), "renewed here after it was given");

    let taken = take(&there, given);
    assert_eq!((taken.len(), taken[0].took), (1, Took::Added));
    let id = taken[0].id.clone();
    assert!(there.serves(Provider::Claude));
    assert_eq!(there.renewed(&id, Provider::Claude).await.unwrap().access, "fresh-r1");
    assert!(desk.renewed("a", Provider::Claude).await.is_err());
    assert_eq!(*renewals.lock().unwrap(), ["r1"], "its refresh token spent by more than the pool that keeps it");

    // Synced again: what the desktop still has is the sign-in from before
    // the host's renewal, and the host's own stays.
    let again = desk.give(&["a".to_owned()], "build").await.unwrap();
    assert_eq!(take(&there, again)[0].took, Took::Kept);
    assert_eq!(sign_in(&there, &id), ("fresh-r1".to_owned(), Some("r1+".to_owned()), None));
    assert_eq!(there.snapshot().saved.accounts.len(), 1, "the same account twice");
}

/// What a sync does to an account the host has: one signed out there, or
/// signed in anew on the desktop since (a later sign-in), gets the
/// desktop's sign-in; one the host can use, of the same sign-in or a
/// later one, is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_updates_only_what_the_host_cant_use_or_has_older() {
    let url = "http://127.0.0.1:9";
    let host_with = |login: i64, signed_out: bool| {
        let mut saved = Saved::default();
        account(&mut saved, "h", "Work@Example.com", "host-r", login);
        if signed_out {
            saved.accounts[0].signed_out = Some("Refused.".into());
        }
        pool(url, saved)
    };
    let given = |login: i64| {
        let mut saved = Saved::default();
        account(&mut saved, "d", "work@example.com", "desk-r", login);
        let desk = pool(url, saved);
        async move { desk.give(&["d".to_owned()], "build").await.unwrap() }
    };
    for (host_login, signed_out, desk_login, took) in [(5, false, 5, Took::Kept), (9, false, 5, Took::Kept), (5, false, 9, Took::Updated), (5, true, 5, Took::Updated)] {
        let there = host_with(host_login, signed_out);
        let taken = take(&there, given(desk_login).await);
        assert_eq!(taken[0].took, took, "host {host_login} (signed out: {signed_out}), desktop {desk_login}");
        let (_, refresh, kept_on) = sign_in(&there, "h");
        assert_eq!(refresh.as_deref(), Some(if took == Took::Updated { "desk-r" } else { "host-r" }));
        assert_eq!(kept_on, None);
        let p = there.snapshot();
        assert_eq!(p.saved.accounts.len(), 1, "matched by its email whatever its case");
        if took == Took::Updated {
            assert!(p.account("h").unwrap().signed_out.is_none(), "still signed out with the sign-in given");
            assert!(p.account("h").unwrap().login >= desk_login);
        }
    }

    // Two desktop rows can resolve to one host row. A pending claim on
    // a different account must not change which login wins.
    let mut saved = Saved::default();
    account(&mut saved, "h", "Work@Example.com", "host-r", 1);
    account(&mut saved, "held", "pending@example.invalid", "pending-r", 1);
    let newer = given(9).await.pop().unwrap();
    let mut older = given(5).await.pop().unwrap();
    older.credential.refresh = Some("older".into());
    for pending in [false, true] {
        saved.accounts[1].redeeming = pending.then(|| ("credit".into(), "request".into()));
        for newer_at in [0, 1] {
            let there = Shared::new(saved.clone(), None, Upstreams::fake(url), || {});
            let mut batch = vec![newer.clone(), older.clone()];
            batch.swap(0, newer_at);
            let taken = take(&there, batch);
            assert_eq!(taken[newer_at].took, Took::Updated);
            assert_eq!(taken[1 - newer_at].took, Took::Kept);
            assert_eq!(sign_in(&there, "h").1.as_deref(), Some("desk-r"));
        }
    }
}

/// A sign-in made in the browser for one row (Sign In Again there, in a
/// host's window), given to the pool: it is that row's where it is that
/// row's account (of two rows with one email, the one asked for, which
/// the email alone would not find; signed out, it works again). Made as
/// another account, it goes to that account's own row, or is added: never
/// over the row asked for, which would show one account while it spent
/// another's quota.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_made_for_a_row_is_that_rows_only_where_it_is_its_account() {
    use olo_token_pool::gateway::Synced;
    let mut saved = Saved::default();
    account(&mut saved, "first", "work@example.com", "r1", 5);
    account(&mut saved, "second", "work@example.com", "r2", 5);
    account(&mut saved, "other", "side@example.com", "r3", 5);
    saved.accounts[1].signed_out = Some("Refused.".into());
    let there = pool("http://127.0.0.1:9", saved);
    let made = |email: &str, refresh: &str, row: &str| Synced {
        name: email.split('@').next().unwrap().into(),
        provider: Provider::Claude,
        email: Some(email.into()),
        plan: None,
        org: None,
        login: olo_token_pool::model::next_login(0),
        for_id: Some(row.into()),
        credential: Credential { access: format!("access-{refresh}"), refresh: Some(refresh.into()), expires_at: Some(now() + 3600), account_id: None },
    };
    let taken = take(&there, vec![made("Work@Example.com", "new-2", "second")]);
    assert_eq!((taken[0].id.as_str(), taken[0].took), ("second", Took::Updated));
    assert_eq!(sign_in(&there, "second").1.as_deref(), Some("new-2"));
    assert!(there.snapshot().account("second").unwrap().signed_out.is_none(), "still signed out with the sign-in made for it");
    assert_eq!(sign_in(&there, "first").1.as_deref(), Some("r1"), "the other row with its email was written over");
    // As another account the pool has: that account's own row.
    let taken = take(&there, vec![made("side@example.com", "new-3", "first")]);
    assert_eq!((taken[0].id.as_str(), taken[0].took), ("other", Took::Updated));
    // As one it hasn't: added.
    let taken = take(&there, vec![made("new@example.com", "new-4", "first")]);
    assert_eq!(taken[0].took, Took::Added);
    assert_eq!(sign_in(&there, "first").1.as_deref(), Some("r1"));
    assert_eq!(there.snapshot().saved.accounts.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_reply_too_large_to_read_leaves_the_accounts_here() {
    for guarded in [false, true] {
        let mut saved = Saved::default();
        account(&mut saved, "a", "a@example.invalid", "", 1);
        account(&mut saved, "b", "b@example.invalid", "", 1);
        // Count the escaping of the label and the receipt on newer replies.
        saved.accounts[1].name = "Sample \"two\"".into();
        let send = |source: &Arc<Shared>| {
            let ids = vec!["a".into(), "b".into()];
            let to = "other".into();
            let ask = if guarded { Ask::GiveForSync { ids, to } } else { Ask::Give { ids, to } };
            tokio::task::block_in_place(|| host::answer(source, ask))
        };
        let small = send(&pool("http://127.0.0.1:0", saved.clone()));
        assert!(small["ok"] == true);
        assert_eq!(small["receipt"].is_string(), guarded);
        let room = host::MOST_SAID - serde_json::to_vec(&small).unwrap().len();
        saved.accounts[1].name.push_str(&"x".repeat(room + 1));
        let source = pool("http://127.0.0.1:0", saved);
        let refused = send(&source);
        assert!(refused["error"].is_string() && refused.get("accounts").is_none(), "gave an unreadable reply");
        {
            let mut p = source.pool.lock().unwrap();
            assert!(p.saved.accounts.iter().all(|a| a.kept_on.is_none()), "the oversized transfer changed ownership");
            p.account_mut("b").unwrap().name.pop();
        }
        let fits = send(&source);
        assert!(fits["ok"] == true);
        assert_eq!(serde_json::to_vec(&fits).unwrap().len(), host::MOST_SAID);
        assert!(source.pool.lock().unwrap().saved.accounts.iter().all(|a| a.kept_on.as_deref() == Some("other")));
        if guarded {
            let receipt = fits["receipt"].as_str().unwrap().to_owned();
            drop(fits);
            source.pool.lock().unwrap().account_mut("b").unwrap().name.push('x');
            assert!(send(&source)["error"].is_string());
            let returned = tokio::task::block_in_place(|| host::answer(&source, Ask::ReturnSync { receipt }));
            assert!(returned["ok"] == true, "an oversized retry invalidated the prior receipt");
        }
    }
}

/// Accounts are given all or none: with one that can't be (signed out
/// here, so its sign-in is no good to anyone), none is marked as gone, and
/// the pool goes on using the others.
#[tokio::test(flavor = "multi_thread")]
async fn accounts_are_given_all_or_none() {
    let mut saved = Saved::default();
    account(&mut saved, "a", "a@example.com", "ra", 1);
    account(&mut saved, "b", "b@example.com", "rb", 1);
    saved.accounts[1].signed_out = Some("Refused.".into());
    let desk = pool("http://127.0.0.1:9", saved);
    let why = desk.give(&["a".to_owned(), "b".to_owned()], "build").await.unwrap_err();
    assert!(why.contains("signed out"), "{why}");
    assert_eq!(sign_in(&desk, "a").2, None, "marked given though nothing was");
    assert!(desk.serves(Provider::Claude));
    assert!(desk.give(&["gone".to_owned()], "build").await.is_err());
    // One given to a pool isn't given to another: its sign-in is the first's.
    let mut given = desk.give(&["a".to_owned()], "build").await.unwrap();
    assert!(desk.give(&["a".to_owned()], "nas").await.unwrap_err().contains("build"));
    // And taken all or none: with one that came with no sign-in, the one
    // before it isn't left added by a sync that said nothing was taken.
    let mut empty = given[0].clone();
    (empty.email, empty.credential.access) = (Some("other@example.com".into()), String::new());
    given.push(empty);
    let there = pool("http://127.0.0.1:9", Saved::default());
    assert!(tokio::task::block_in_place(|| there.take(given, "desk")).is_err());
    assert!(there.snapshot().saved.accounts.is_empty(), "an account added by a sync that was refused");

    // A failed save here cannot send credentials or a vault diagnostic.
    let dir = test_dir::new("pool-give-save-");
    let store = Store::with_key(dir.path().join("pool.vault"), [3; 32]);
    let mut saved = Saved::default();
    account(&mut saved, "held", "work@example.invalid", "private", 1);
    store.save(&saved).unwrap();
    std::fs::create_dir(store.lock_path()).unwrap();
    let giver = Shared::new(saved, Some(store), Upstreams::fake("http://127.0.0.1:0"), || {});
    giver.set_runtime(tokio::runtime::Handle::current());
    let refused = tokio::task::block_in_place(|| host::answer(&giver, Ask::GiveForSync { ids: vec!["held".into()], to: "build".into() }));
    let detail = giver.snapshot().save_error.unwrap();
    assert!(refused["error"].is_string() && refused.as_object().unwrap().len() == 1);
    assert!(!refused["error"].as_str().unwrap().contains(&detail));
    assert!(sign_in(&giver, "held").2.is_none());
}

/// A failed write can still reach the vault on the next save. Both
/// generations of sender would reclaim a sign-in on a plain refusal.
#[test]
fn a_failed_sync_save_never_returns_a_sign_in_the_receiver_can_use() {
    let mut replies = Vec::new();
    for (guarded, existing) in [(false, true), (false, false), (true, true), (true, false)] {
        let dir = test_dir::new("pool-sync-save-");
        let path = dir.path().join("pool.vault");
        let store = Store::with_key(path.clone(), [7; 32]);
        let lock = store.lock_path();
        let mut saved = Saved::default();
        if existing {
            account(&mut saved, "here", "work@example.invalid", "first", 1);
        }
        store.save(&saved).unwrap();
        std::fs::create_dir(&lock).unwrap();
        let receiver = Shared::new(saved, Some(store), Upstreams::fake("http://127.0.0.1:0"), || {});
        let accounts = vec![sync_account()];
        let from = "desktop".into();
        let ask = if guarded { Ask::ChangeAccount { change: host::AccountChange::Take { accounts, from }, confirmation: None } } else { Ask::Take { accounts, from } };
        replies.push(host::answer(&receiver, ask));
        assert!(!receiver.serves(Provider::Claude), "the receiver used an unsaved sign-in");

        std::fs::remove_dir(&lock).unwrap();
        receiver.keep(Duration::from_secs(5)).unwrap();
        assert!(receiver.serves(Provider::Claude));
        let after = Store::with_key(path, [7; 32]).read().unwrap();
        assert_eq!(after.accounts.len(), 1);
        assert_eq!(after.credentials[&after.accounts[0].id].refresh.as_deref(), Some("transferred"));
        assert!(after.accounts[0].kept_on.is_none());
    }
    for reply in replies {
        // A legacy client must see neither an error nor a taken batch.
        assert_eq!(reply, json!({"transfer_uncertain": true}));
    }
}

fn sync_account() -> olo_token_pool::gateway::Synced {
    olo_token_pool::gateway::Synced {
        name: "Work".into(),
        provider: Provider::Claude,
        email: Some("work@example.invalid".into()),
        login: 2,
        plan: None,
        org: None,
        for_id: None,
        credential: Credential { access: "second".into(), refresh: Some("transferred".into()), expires_at: None, account_id: None },
    }
}

/// A person signs in on the newly visible row while the original
/// transfer is still waiting for the vault.
#[test]
fn a_failed_sync_save_cannot_delete_a_later_sign_in_on_the_new_row() {
    let dir = test_dir::new("pool-sync-replaced-");
    let path = dir.path().join("pool.vault");
    let store = Store::with_key(path.clone(), [4; 32]);
    let lock = store.lock_path();
    std::fs::create_dir(&lock).unwrap();
    let edit = Arc::new(Mutex::new(None::<std::sync::Weak<Shared>>));
    let first = edit.clone();
    let caller = std::thread::current().id();
    let receiver = Shared::new(Saved::default(), Some(store), Upstreams::fake("http://127.0.0.1:0"), move || {
        if std::thread::current().id() != caller {
            return;
        }
        let once = first.lock().unwrap().take();
        if let Some(pool) = once.and_then(|weak| weak.upgrade()) {
            let id = pool.snapshot().saved.accounts[0].id.clone();
            let fresh = Credential { access: "third".into(), refresh: Some("independent".into()), expires_at: None, account_id: None };
            let said = olo_token_pool::gateway::SignedInAs { email: Some("other@example.invalid".into()), separate: true, ..Default::default() };
            pool.reauth_as(&id, fresh, said).unwrap();
        }
    });
    *edit.lock().unwrap() = Some(Arc::downgrade(&receiver));
    let change = host::AccountChange::Take { accounts: vec![sync_account()], from: "desktop".into() };
    let reply = host::answer(&receiver, Ask::ChangeAccount { change, confirmation: None });
    std::fs::remove_dir(&lock).unwrap();
    receiver.keep(Duration::from_secs(5)).unwrap();
    let after = Store::with_key(path, [4; 32]).read().unwrap();
    assert_eq!(after.accounts.len(), 1, "failed save discarded the later sign-in");
    assert_eq!(after.accounts[0].email.as_deref(), Some("other@example.invalid"));
    assert_eq!(after.credentials[&after.accounts[0].id].refresh.as_deref(), Some("independent"));
    assert_eq!(reply, json!({"transfer_uncertain": true}));
}

/// A decision can take long enough for the giver to remove an account,
/// sign in again or complete another transfer to the same host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returned_sync_cannot_recreate_or_reclaim_a_later_sign_in() {
    let mut saved = Saved::default();
    for id in ["removed", "replaced", "again", "same"] {
        account(&mut saved, id, &format!("{id}@example.invalid"), id, 1);
    }
    let source = pool("http://127.0.0.1:0", saved);
    let send = |ask| tokio::task::block_in_place(|| host::answer(&source, ask));
    let give = |ids: &[&str]| {
        let reply = send(Ask::GiveForSync { ids: ids.iter().map(|s| s.to_string()).collect(), to: "build".into() });
        assert_eq!(reply["ok"], true);
        reply
    };
    let cancel = |reply: &Value| send(Ask::ReturnSync { receipt: reply["receipt"].as_str().unwrap().into() });
    let first = give(&["removed", "replaced", "again", "same"]);
    source.remove("removed").unwrap();
    let new = Credential { access: "new".into(), refresh: Some("new".into()), expires_at: Some(now() + 3600), account_id: None };
    let said = olo_token_pool::gateway::SignedInAs { email: Some("new@example.invalid".into()), separate: true, ..Default::default() };
    source.reauth_as("replaced", new, said).unwrap();
    let second = give(&["again"]);
    assert!(cancel(&second)["error"].is_string(), "a refused retry reclaimed an earlier transfer of unknown outcome");
    assert_eq!(cancel(&first)["ok"], true);
    let after = source.snapshot();
    assert_eq!(after.saved.accounts.len(), 3, "cancel restored a removed or replaced account");
    assert_eq!(after.account("again").unwrap().kept_on.as_deref(), Some("build"), "the latest transfer was undone");
    assert!(after.saved.credentials["replaced"].access == "new");
    let same = after.account("same").unwrap();
    assert!(same.kept_on.is_none() && same.login == 1, "cancel changed the original login");
    let _third = give(&["same"]);
    assert!(cancel(&first)["error"].is_string());
    assert_eq!(source.snapshot().account("same").unwrap().kept_on.as_deref(), Some("build"), "a replay reclaimed a later transfer");
}

/// One asking put to a pool's socket, and its answer.
fn ask(path: &std::path::Path, ask: &Ask) -> Value {
    let mut stream = UnixStream::connect(path).unwrap();
    stream.write_all(format!("{}\n", serde_json::to_string(ask).unwrap()).as_bytes()).unwrap();
    serde_json::from_str(&host::read_said(&stream, Duration::from_secs(20)).unwrap()).unwrap()
}

#[test]
fn an_unanswered_reset_needs_the_same_confirmation_on_the_control_socket() {
    let dir = test_dir::new("olo-pool-pending-");
    let path = dir.path().join("pool-host.sock");
    let mut saved = Saved::default();
    account(&mut saved, "a", "work@example.invalid", "private", 1);
    account(&mut saved, "b", "home@example.invalid", "other", 1);
    saved.accounts[0].redeeming = Some(("private-grant".into(), "private-request".into()));
    let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:0"), || {});
    host::serve_at(s.clone(), path.clone()).unwrap();
    let remove = || ask(&path, &Ask::Remove { id: "a".into() });
    let refusal = remove();
    assert!(refusal["error"].is_string() && refusal["confirm_reset"].is_object(), "a legacy remove discarded the pending request");
    assert!(!refusal.to_string().contains("private"));
    let view = ask(&path, &Ask::View { running: false });
    assert_eq!(view["accounts"][0]["id"], "a");
    assert!(!view.to_string().contains("private"), "a window received the raw reset request or sign-in");
    let approved = |id: &str, proof: &Value| {
        let change = json!({"do":"change_account", "change":{"do":"remove","id":id}, "confirmation":proof});
        ask(&path, &serde_json::from_value(change).unwrap())
    };
    let proof = &refusal["confirm_reset"];
    assert!(approved("b", proof)["error"].is_string());
    assert_eq!(s.snapshot().saved.accounts.len(), 2);
    s.rename("a", "Renamed").unwrap();
    assert!(approved("a", proof)["error"].is_string(), "the old prompt named a different account");
    let current = remove()["confirm_reset"].clone();
    {
        let mut p = s.pool.lock().unwrap();
        p.saved.accounts.reverse();
        let a = p.account_mut("a").unwrap();
        assert!(a.redeeming.is_some());
        a.redeeming = Some(("credit".into(), "new-request".into()));
    }
    assert!(approved("a", &current)["error"].is_string(), "an old choice discarded a newer request");
    let current = remove()["confirm_reset"].clone();
    s.pool.lock().unwrap().account_mut("a").unwrap().login += 1;
    assert!(approved("a", &current)["error"].is_string(), "an old choice discarded another sign-in");
    s.pool.lock().unwrap().account_mut("a").unwrap().redeeming = None;
    assert!(approved("a", &current)["error"].is_string(), "a stale choice removed a settled account");
    s.pool.lock().unwrap().account_mut("a").unwrap().redeeming = Some(("credit".into(), "next-request".into()));
    let current = remove()["confirm_reset"].clone();
    assert_eq!(approved("a", &current)["ok"], true);
    let remaining = s.snapshot().saved;
    assert!(remaining.accounts.len() == 1 && remaining.accounts[0].id == "b" && !remaining.credentials.contains_key("a"));
}

#[test]
fn an_unanswered_reset_chosen_by_codex_stays_in_its_workspace() {
    use olo_token_pool::gateway::{ChangeError, SignedInAs};
    let mut saved = Saved::default();
    account(&mut saved, "a", "work@example.invalid", "private", 1);
    saved.accounts[0].provider = Provider::Codex;
    saved.accounts[0].redeeming = Some((String::new(), "prior".into()));
    // Older files can have no workspace ID. A renewed access token
    // with the original refresh token is still the same sign-in.
    let old = Shared::new(saved.clone(), None, Upstreams::fake("http://127.0.0.1:0"), || {});
    let mut renewed = saved.credentials["a"].clone();
    renewed.access = "refreshed".into();
    let owner = SignedInAs { email: Some("work@example.invalid".into()), separate: true, ..Default::default() };
    assert!(old.reauth_as("a", renewed, owner.clone()).is_some());
    let another = Credential { access: "different".into(), refresh: Some("different".into()), expires_at: None, account_id: None };
    let proposed = Account::new("new".into(), "Work".into(), Provider::Codex);
    let change = old.take_sign_in_confirmed(Some("a"), proposed, another, owner, None, |_| true);
    assert!(matches!(change, Err(ChangeError::Confirm(_))), "matching addresses with two unknown workspaces lost the pending request");
    assert!(old.snapshot().account("a").unwrap().redeeming.is_some());

    saved.credentials.get_mut("a").unwrap().account_id = Some("team".into());
    let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:0"), || {});
    let sign_in = |workspace: Option<&str>, proof| {
        let said = SignedInAs { email: Some("WORK@example.invalid".into()), separate: true, ..Default::default() };
        let cred = Credential { access: "new".into(), refresh: None, expires_at: None, account_id: workspace.map(str::to_owned) };
        s.take_sign_in_confirmed(Some("a"), Account::new("next".into(), "Next".into(), Provider::Codex), cred, said, proof, |_| true)
    };
    sign_in(Some("team"), None).unwrap().unwrap();
    let Err(ChangeError::Confirm(choice)) = sign_in(Some("other"), None) else { panic!("the new workspace was not confirmed") };
    assert!(sign_in(None, Some(&choice)).is_err(), "an unknown workspace used a decision about another one");
    assert!(s.snapshot().account("a").unwrap().redeeming.as_ref().is_some_and(|(id, req)| id.is_empty() && req == "prior"));
    sign_in(Some("other"), Some(&choice)).unwrap().unwrap();
    let updated = s.snapshot();
    assert!(updated.account("a").unwrap().redeeming.is_none());
    assert_eq!(updated.saved.credentials["a"].account_id.as_deref(), Some("other"));
}

#[test]
fn an_unanswered_reset_stops_a_whole_sync_before_any_account_changes() {
    let mut saved = Saved::default();
    account(&mut saved, "a", "work@example.invalid", "private", 1);
    saved.accounts[0].org = Some("org-a".into());
    saved.accounts[0].redeeming = Some(("credit".into(), "private-request".into()));
    let s = Shared::new(saved.clone(), None, Upstreams::fake("http://127.0.0.1:0"), || {});
    let sign_in = |email: &str, org: &str| olo_token_pool::gateway::Synced {
        name: "New".into(),
        provider: Provider::Claude,
        email: Some(email.into()),
        org: Some(org.into()),
        plan: None,
        login: 2,
        for_id: None,
        credential: Credential { access: org.into(), refresh: Some(format!("r-{org}")), expires_at: None, account_id: None },
    };
    let batch = vec![sign_in("other@example.invalid", "org-b"), sign_in("WORK@example.invalid", "org-new")];
    let mut both = saved.clone();
    account(&mut both, "b", "other@example.invalid", "other", 1);
    both.accounts[1].org = Some("org-before".into());
    both.accounts[1].redeeming = Some(("credit-b".into(), "request-b".into()));
    let many = Shared::new(both.clone(), None, Upstreams::fake("http://127.0.0.1:0"), || {});
    let split = host::answer(&many, Ask::Take { accounts: batch.clone(), from: "desktop".into() });
    assert!(split["error"].is_string() && split["confirm_reset"].is_null(), "one answer would affect two accounts");
    assert!(many.snapshot().saved.accounts == both.accounts);
    let duplicate = vec![sign_in("WORK@example.invalid", "org-a"), sign_in("work@example.invalid", "org-new")];
    let conflict = host::answer(&s, Ask::Take { accounts: duplicate, from: "desktop".into() });
    assert!(conflict["not_taken"] == true && conflict["confirm_reset"].is_null(), "two writes targeted the account with a pending claim");
    let refusal = host::answer(&s, Ask::Take { accounts: batch.clone(), from: "desktop".into() });
    assert!(refusal["error"].is_string() && refusal["confirm_reset"].is_object(), "Sync reused a claim in a different organization");
    assert_eq!(refusal["not_taken"], true);
    let confirm = |accounts| {
        let change = json!({"do":"change_account", "change":{"do":"take", "accounts": accounts, "from":"desktop"}, "confirmation": refusal["confirm_reset"]});
        host::answer(&s, serde_json::from_value(change).unwrap())
    };
    let mut other = batch.clone();
    other[1].org = Some("wrong".into());
    assert!(confirm(other)["error"].is_string());
    let unchanged = s.snapshot().saved;
    assert!(unchanged.accounts == saved.accounts && unchanged.credentials == saved.credentials);
    assert_eq!(confirm(batch)["ok"], true);
    let updated = s.snapshot().saved;
    assert_eq!(updated.accounts.len(), 2);
    assert!(updated.accounts[0].redeeming.is_none() && updated.accounts[0].org.as_deref() == Some("org-new"));
}

/// A pool is shown and managed over its control socket, as Rex's window
/// of a host's pool does it: its accounts as a view (never a sign-in),
/// renamed, paused and removed there, and a watch told of each change. A
/// desktop's pool isn't stopped over it: its session starts and stops it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_is_shown_and_managed_over_its_socket() {
    let dir = test_dir::new("olo-pool-socket-");
    let path = dir.path().join("pool-host.sock");
    let mut saved = Saved::default();
    account(&mut saved, "a", "work@example.com", "secret-refresh", 1);
    let vault = dir.path().join("pool.vault");
    let store = || Store::with_key(vault.clone(), [3; 32]);
    let shared = Shared::new(saved, Some(store()), Upstreams::fake("http://127.0.0.1:9"), || {});
    shared.set_runtime(tokio::runtime::Handle::current());
    host::serve_at(shared.clone(), path.clone()).unwrap();
    let asked = |a: Ask| {
        let path = path.clone();
        tokio::task::block_in_place(move || ask(&path, &a))
    };

    let said = asked(Ask::View { running: false });
    assert!(!said.to_string().contains("secret-refresh") && !said.to_string().contains("access-secret"), "a sign-in in what a window is shown");
    let view: View = serde_json::from_value(said).unwrap();
    assert_eq!((view.version, view.accounts.len(), view.accounts[0].name.as_str()), (host::VERSION, 1, "work"));
    assert!(view.sign_ins["a"].renewable && view.loaded && !view.off);

    // A watch: the view now, and again once something changes.
    let mut watch = std::io::BufReader::new(UnixStream::connect(&path).unwrap());
    watch.get_mut().write_all(b"{\"do\":\"watch\"}\n").unwrap();
    watch.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut line = String::new();
    tokio::task::block_in_place(|| watch.read_line(&mut line)).unwrap();
    assert_eq!(serde_json::from_str::<View>(&line).unwrap().accounts[0].name, "work");

    assert_eq!(asked(Ask::Rename { id: "a".into(), name: " Work Max ".into() })["ok"], true);
    assert_eq!(asked(Ask::Enable { id: "a".into(), on: false })["ok"], true);
    line.clear();
    tokio::task::block_in_place(|| watch.read_line(&mut line)).unwrap();
    let seen: View = serde_json::from_str(&line).expect("the watch said nothing of the change");
    assert_eq!((seen.accounts[0].name.as_str(), seen.accounts[0].enabled), ("Work Max", false));

    // Not a host's: neither stopped nor handed over to another version.
    assert!(asked(Ask::Stop)["error"].is_string());
    assert!(!shared.drain.retired());
    assert_eq!(asked(Ask::Remove { id: "a".into() })["name"], "Work Max");
    assert!(asked(Ask::Remove { id: "a".into() })["error"].is_string());
    let view: View = serde_json::from_value(asked(Ask::View { running: false })).unwrap();
    assert!(view.accounts.is_empty());

    // What a host's Rex window shows is that view, on a pool of its own
    // that holds nothing: the same rows, none of them its to serve.
    let shown = Shared::new(Saved::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
    shown.show(&seen);
    assert_eq!(shown.snapshot().account("a").map(|a| a.name.clone()).as_deref(), Some("Work Max"));
    assert!(!shown.serves(Provider::Claude));

    drop(watch);
    // The listener still holds the pool. Finish the queued removal
    // before its saver can recreate the private directory after cleanup.
    let removed = tokio::task::block_in_place(|| {
        shared.keep(Duration::from_secs(20)).unwrap();
        store().read().unwrap()
    });
    assert!(vault.is_file() && removed.accounts.is_empty() && removed.credentials.is_empty(), "the account removal had not reached the private vault");
}

/// `Ask::Stop` flushes pending vault writes BEFORE retiring `drain`, so
/// rotated refresh tokens and queued bookkeeping are never lost on stop.
#[tokio::test(flavor = "multi_thread")]
async fn ask_stop_flushes_pending_writes_before_retiring() {
    let dir = test_dir::new("olo-pool-stop-");
    let vault = dir.path().join("pool.vault");
    let key = [7u8; 32];
    let store = Store::with_key(vault.clone(), key);
    let mut saved = Saved::default();
    let mut a = Account::new("a".into(), "A".into(), Provider::Claude);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("a".into(), Credential { access: "old".into(), refresh: Some("rotated-1".into()), expires_at: Some(now() + 3600), account_id: None });
    store.save(&saved).unwrap();

    let shared = Shared::new(saved, Some(store), Upstreams::fake("http://127.0.0.1:9"), || {});
    shared.set_hosted();
    {
        let mut p = shared.pool.lock().unwrap();
        p.saved.credentials.get_mut("a").unwrap().refresh = Some("rotated-2".into());
        p.account_mut("a").unwrap().total.requests = 42;
    }
    shared.noted();
    let said = host::answer(&shared, Ask::Stop);
    assert_eq!(said["stopping"], true);
    assert!(shared.drain.retired(), "stop retires drain after flushing");
    let reopened = Store::with_key(vault, key).read().unwrap();
    assert_eq!(reopened.credentials["a"].refresh.as_deref(), Some("rotated-2"), "rotated refresh token must survive Ask::Stop");
    assert_eq!(reopened.accounts[0].total.requests, 42, "queued bookkeeping must survive Ask::Stop");
}
