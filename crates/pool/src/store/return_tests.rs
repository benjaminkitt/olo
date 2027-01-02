//! The way back from Account Pool, each step asked for over the private
//! socket as Armada's daemon asks. A stand-in for the providers takes each
//! refresh token once, as they do.
use super::*;
use crate::{
    clients,
    intercept::{self, Route},
    model::TEST_TIME,
};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::net::{UnixListener, UnixStream},
    sync::{Mutex, atomic::Ordering::Relaxed},
};

const NOON: i64 = 1_900_000_000;

struct Host {
    _daemon: UnixListener,
    socket: PathBuf,
    pool: Arc<Shared>,
    runtime: tokio::runtime::Runtime,
    provider: String,
    gateway: String,
    /// What the provider saw: the sign-in of each request, and “renews”
    /// with the refresh token that it was given.
    seen: Arc<Mutex<Vec<String>>>,
}

impl Host {
    /// Token Manager's accounts, on or off. Each sign-in lasts an hour and
    /// says whose it is.
    fn new(accounts: &[(&str, Provider, bool)], record: Option<Value>) -> Self {
        let store = fixture("default");
        TEST_TIME.store(NOON, Relaxed);
        let mut saved = Saved::default();
        for &(name, provider, on) in accounts {
            let mut account = Account::new(name.into(), name.into(), provider);
            account.enabled = on;
            saved.accounts.push(account);
            let sign_in = Credential { access: format!("{name}-access"), refresh: Some(format!("{name}-refresh")), expires_at: Some(NOON + 3600), account_id: None };
            saved.credentials.insert(name.into(), sign_in);
        }
        store.save(&saved).unwrap();
        if let Some(record) = record {
            clients::require_accounts(true).unwrap();
            store.write_ownership(&serde_json::to_vec(&record).unwrap()).unwrap();
        }
        ownership::start();

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let listen = || runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let (upstream, listener) = (listen(), listen());
        let provider = format!("http://{}", upstream.local_addr().unwrap());
        let gateway = listener.local_addr().unwrap();
        let seen = Arc::default();
        let pool = Shared::new(saved, Some(store), Upstreams::fake(&provider), || {});
        let (stand_in, routes) = (stand_in(&seen), crate::gateway::router(pool.clone(), gateway.port()));
        runtime.spawn(async move { axum::serve(upstream, stand_in).await.unwrap() });
        runtime.spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let daemon = UnixListener::bind(std::env::var_os("OLO_ARMADA_SOCK").unwrap()).unwrap();
        let socket = std::env::temp_dir().join("pool.sock");
        crate::host::serve_at(pool.clone(), socket.clone()).unwrap();
        Self { _daemon: daemon, socket, pool, runtime, provider, gateway: format!("http://{gateway}"), seen }
    }

    fn step(&self, provider: Provider, step: &str, generation: u64, target: &str) -> Value {
        ask(&self.socket, provider, step, generation, target)
    }

    /// The whole change in the daemon's order. It goes on with one that
    /// stopped half-way, which has raised the generation already.
    fn change(&self, provider: Provider, target: &str) {
        let now = self.step(provider, "inspect", 0, target);
        assert_eq!(now["proxy_ready"], true, "the daemon refuses {target} for {}: {now}", provider.client());
        let generation = now["generation"].as_u64().unwrap() - u64::from(!now["pending"].is_null());
        for step in ["begin", "drain", "finish"] {
            let said = self.step(provider, step, generation, target);
            assert_eq!(said["managed"], "ok", "{} {step} for {target}", provider.client());
        }
        let now = self.step(provider, "inspect", 0, target);
        assert!(now["mode"] == target && now["pending"].is_null() && now["busy"] == false, "{now}");
    }

    /// One request of the program's client, by its status and what the
    /// provider saw of it.
    fn request(&self, provider: Provider) -> (u16, Vec<String>) {
        self.seen();
        let (route, body) = match provider {
            Provider::Claude => ("claude/v1/messages", json!({"model":"claude-opus-5-5", "messages":[]})),
            _ => ("codex/v1/responses", json!({"model":"gpt-5.4", "input":[]})),
        };
        (self.post(&format!("{}/{route}", self.gateway), &body), self.seen())
    }

    /// The client on this computer renews the sign-in that it shares with
    /// one of Token Manager's accounts.
    fn client_renews(&self, name: &str) {
        let token = format!("{name}-refresh");
        assert_eq!(self.post(&format!("{}/oauth", self.provider), &json!({"grant_type":"refresh_token", "refresh_token":token})), 200);
        assert_eq!(self.seen(), [format!("renews {token}")]);
    }

    fn post(&self, url: &str, body: &Value) -> u16 {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        self.runtime.block_on(async { client.post(url).json(body).send().await.unwrap().status().as_u16() })
    }

    fn seen(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

fn stand_in(seen: &Arc<Mutex<Vec<String>>>) -> Router {
    let (renewals, requests) = (seen.clone(), seen.clone());
    let spent = Arc::new(Mutex::new(BTreeSet::new()));
    let renew = move |Json(ask): Json<Value>| {
        let token = ask["refresh_token"].as_str().unwrap().to_owned();
        let name = token.split('-').next().unwrap().to_owned();
        renewals.lock().unwrap().push(format!("renews {token}"));
        std::future::ready(if spent.lock().unwrap().insert(token) {
            (StatusCode::OK, Json(json!({"access_token":format!("{name}-renewed"), "refresh_token":format!("{name}-next"), "expires_in":3600})))
        } else {
            (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"})))
        })
    };
    let answer = move |headers: HeaderMap| {
        let sign_in = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("none");
        requests.lock().unwrap().push(sign_in.trim_start_matches("Bearer ").to_owned());
        std::future::ready("{}")
    };
    Router::new().route("/oauth", post(renew)).fallback(answer)
}

fn ask(socket: &Path, provider: Provider, step: &str, generation: u64, target: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    // The daemon gives each change an ID. These are numbered by the
    // generation that they lead to.
    let operation = format!("{:016x}", generation + 1);
    let request = json!({"do":"ownership", "revision":1, "provider":provider, "step":step, "generation":generation, "operation":operation, "target":target});
    writeln!(stream, "{request}").unwrap();
    serde_json::from_str(&crate::host::read_said(&stream, HANG_GUARD).unwrap()).unwrap()
}

/// The program's accounts in the vault: each name, whether the account is
/// on, and its refresh token.
fn kept(provider: Provider) -> Vec<(String, bool, Option<String>)> {
    let (_, saved) = Store::open().unwrap();
    let refresh = |id: &String| saved.credentials.get(id).and_then(|c| c.refresh.clone());
    saved.accounts.iter().filter(|a| a.provider == provider).map(|a| (a.id.clone(), a.enabled, refresh(&a.id))).collect()
}

#[test]
#[ignore = "live: two programs leave a private pool and come back, twice"]
fn a_program_comes_back_to_its_accounts_and_its_client_to_the_proxy() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::return_tests::a_program_comes_back_to_its_accounts_and_its_client_to_the_proxy", "socket");
    }
    let accounts = [("ana", Provider::Claude, true), ("kim", Provider::Claude, false), ("lee", Provider::Codex, true), ("sam", Provider::Codex, false)];
    let host = Host::new(&accounts, None);
    let port = intercept::port();
    for (provider, settings, name) in [(Provider::Claude, "claude/settings.json", "ana"), (Provider::Codex, "codex/.env", "lee")] {
        let settings = || fs::read(std::env::temp_dir().join(settings)).ok();
        clients::set(provider, true, port).unwrap();
        let (pointed, accounts) = (settings(), kept(provider));
        // The person paused the client. Choosing Token Manager ends that.
        clients::set(provider, false, port).unwrap();
        host.pool.set_paused(provider, true);
        for _ in 0..2 {
            host.change(provider, "account_pool");
            assert!(settings() != pointed, "{} still went through Token Manager", provider.client());
            assert_eq!(host.request(provider), (403, vec![]));
            host.change(provider, "token_pool");
            assert!(settings() == pointed, "{} was not pointed at Token Manager again", provider.client());
            assert!(clients::enabled(provider, port) && !host.pool.paused(provider));
            assert_eq!(kept(provider), accounts);
            assert_eq!(host.request(provider), (200, vec![format!("{name}-access")]));
        }
    }
}

#[test]
#[ignore = "live: a parked sign-in that its client used up, against a stand-in provider"]
fn a_sign_in_used_up_while_it_was_parked_stops_only_its_own_account() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::return_tests::a_sign_in_used_up_while_it_was_parked_stops_only_its_own_account", "socket");
    }
    // The first account of each was added from the sign-in that the client
    // already had on this computer, so both hold the same refresh token.
    let programs = [(Provider::Claude, "ana", "kim"), (Provider::Codex, "lee", "sam")];
    let accounts = programs.map(|(provider, shared, other)| [(shared, provider, true), (other, provider, true)]);
    let host = Host::new(accounts.as_flattened(), None);
    for (provider, shared, _) in programs {
        assert_eq!(host.request(provider), (200, vec![format!("{shared}-access")]));
        host.change(provider, "account_pool");
        host.client_renews(shared);
    }
    TEST_TIME.store(NOON + 3601, Relaxed);
    for (provider, shared, other) in programs {
        host.change(provider, "token_pool");
        assert!(host.seen().is_empty(), "the change itself asked the provider for something");
        // The request that meets the refusal goes on with the other account.
        let went_on = vec![format!("renews {shared}-refresh"), format!("renews {other}-refresh"), format!("{other}-renewed")];
        assert_eq!(host.request(provider), (200, went_on));
        // Nothing tries the refused sign-in again.
        assert_eq!(host.request(provider), (200, vec![format!("{other}-renewed")]));
        host.runtime.block_on(host.pool.sync(None));
        assert!(!host.seen().iter().any(|what| what.contains(shared)), "a quota check used the refused sign-in");
        // The window shows this reason beside Sign In Again.
        let signed_out = |name| host.pool.snapshot().account(name).unwrap().signed_out.clone();
        assert!(signed_out(shared).is_some_and(|why| why.starts_with("Refreshing the sign-in: HTTP 400")));
        assert_eq!(signed_out(other), None);
        // Without another account a request is refused at once.
        host.pool.set_enabled(other, false).unwrap();
        assert_eq!(host.request(provider), (503, vec![]));
    }
}

#[test]
#[ignore = "live: ownership records of earlier releases in a private pool"]
fn a_record_of_an_earlier_release_leads_back() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::return_tests::a_record_of_an_earlier_release_leads_back", "socket");
    }
    // Claude Code's return stopped half-way. Codex never had an account in
    // Token Manager here. Antigravity's is from before it left there.
    let record = json!({"programs":{
        "claude":{"mode":"account_pool", "generation":4, "parked":["ana", "kim"], "pending":{"id":"0000000000000004", "phase":"draining", "target":"token_pool"}},
        "codex":{"mode":"account_pool", "generation":3, "parked":[]},
        "agy":{"mode":"account_pool", "generation":2, "parked":["lee"]}
    }});
    let host = Host::new(&[("ana", Provider::Claude, true), ("kim", Provider::Claude, false), ("lee", Provider::Antigravity, true)], Some(record));
    for (provider, target) in [(Provider::Claude, "token_pool"), (Provider::Codex, "token_pool"), (Provider::Antigravity, "direct")] {
        assert!(host.pool.check_sign_in(provider).is_err());
        host.change(provider, target);
        assert!(host.pool.check_sign_in(provider).is_ok(), "nobody can add an account of {}", provider.client());
    }
    assert_eq!(host.request(Provider::Claude), (200, vec!["ana-access".to_owned()]));
    assert!(matches!(host.pool.route(Provider::Codex), Route::Direct(_)), "Codex can't use its own sign-in until Token Manager has one");
    // An earlier release reads the same fields after a downgrade.
    let record = json!({"programs":{
        "claude":{"mode":"token_pool", "generation":4, "parked":[]},
        "codex":{"mode":"token_pool", "generation":4, "parked":[]},
        "agy":{"mode":"direct", "generation":3, "parked":[]}
    }});
    assert_eq!(ownership_bytes(), record);
}

#[test]
#[ignore = "live: a private pool that can't read its vault"]
fn a_return_waits_until_token_manager_can_read_its_accounts() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::return_tests::a_return_waits_until_token_manager_can_read_its_accounts", "socket");
    }
    let record = json!({"programs":{"claude":{"mode":"account_pool", "generation":1, "parked":["ana"]}}});
    let host = Host::new(&[("ana", Provider::Claude, true)], Some(record.clone()));
    fs::write(path(), b"damaged").unwrap();
    // A pool that starts now opens no vault at all.
    let started = std::env::temp_dir().join("started.sock");
    crate::host::serve_at(Shared::new(Saved::default(), None, Upstreams::fake("http://127.0.0.1:0"), || {}), started.clone()).unwrap();
    for socket in [&host.socket, &started] {
        // The daemon says “Token Manager isn’t ready on this host.” for
        // this answer, and only for this one or none.
        let now = ask(socket, Provider::Claude, "inspect", 1, "token_pool");
        assert_eq!((&now["managed"], &now["mode"], &now["proxy_ready"]), (&json!("ok"), &json!("account_pool"), &json!(false)));
        assert_ne!(ask(socket, Provider::Claude, "begin", 1, "token_pool")["managed"], "ok");
        // Otherwise it would stop Codex's agents for a change that can't begin.
        assert_ne!(ask(socket, Provider::Codex, "inspect", 0, "account_pool")["managed"], "ok");
    }
    assert_eq!(ownership_bytes(), record);
}

#[test]
#[ignore = "live: a run ends and its program comes back while a private pool is in use"]
fn a_lock_held_for_a_moment_stops_neither_a_last_save_nor_a_change() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::return_tests::a_lock_held_for_a_moment_stops_neither_a_last_save_nor_a_change", "socket");
    }
    let record = json!({"programs":{"codex":{"mode":"account_pool", "generation":SAM.generation, "parked":["lee"]}}});
    let host = Host::new(&[("lee", SAM.provider, true)], Some(record));
    SAM.save(&host.pool, "sam", None, codex(), None).unwrap();
    // The pool saves after each step, and the daemon shares the folder
    // while it starts an agent of another program.
    let in_use = || {
        let store = lock_within(&path().with_extension("lock"), Duration::ZERO).unwrap();
        let folder = fs::File::open(olo_xdg::config_dir()).unwrap();
        folder.lock_shared().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop((store, folder));
        })
    };
    let mut agent = UnixStream::connect(&host.socket).unwrap();
    let said = |agent: &UnixStream| crate::host::read_said(agent, HANG_GUARD).unwrap();
    writeln!(agent, "{}", json!({"do":"manage", "run":run(SAM)})).unwrap();
    assert_eq!(said(&agent), r#"{"managed":"ok"}"#);
    let free = in_use();
    agent.write_all(b"F").unwrap();
    assert_eq!(said(&agent), r#"{"managed":"ok"}"#, "the run's last save was refused");
    free.join().unwrap();
    for step in ["inspect", "begin", "drain", "finish"] {
        let free = in_use();
        assert_eq!(host.step(SAM.provider, step, SAM.generation, "token_pool")["managed"], "ok", "{step}");
        free.join().unwrap();
    }
}
