//! An upgrade of the pool, against a fake provider: handed over to a new
//! copy, what is under way finishes in the old one while the new answers
//! what comes at once; the old way, what comes meanwhile waits and is
//! answered by the new version on the socket handed over; two copies at
//! once renew a sign-in only once; and a client turned off mid-way has
//! its next request passed through, with nothing restarted. Never a real
//! account or service.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use olo_sync::Mutex;
use std::{sync::Arc, time::Duration};

use axum::{Router, body::Body, http::HeaderMap, response::Response, routing::post};
use olo_token_pool::{
    authority::Authority,
    gateway::Shared,
    intercept,
    model::{Account, Credential, Provider, now},
    store::Saved,
    upstream::Upstreams,
};
use serde_json::json;

/// Held by the tests that hand sockets or a predecessor over through the
/// environment (one process's, shared by the tests running at once).
static ENV: Mutex<()> = Mutex::new(());

const HANG_GUARD: Duration = Duration::from_secs(75);

/// The sign-ins the fake saw, in order.
type Seen = Arc<Mutex<Vec<String>>>;

/// The copy `old` hands over to, made by `make` with the pipe by which it
/// knows `old` is still finishing (as `ui::hand_over` starts one; here in
/// one process, so the descriptor named is the new copy's own from then).
fn successor(old: &Shared, make: impl FnOnce() -> Arc<Shared>) -> Arc<Shared> {
    let fd = old.drain.finishing().expect("a pipe");
    // SAFETY: the tests that use the variable hold ENV.
    unsafe { std::env::set_var(olo_token_pool::drain::FINISHING_ENV, std::os::fd::IntoRawFd::into_raw_fd(fd).to_string()) };
    make()
}

/// A provider whose answers stream for `slow`.
fn fake(seen: Seen, slow: Duration) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").trim_start_matches("Bearer ").to_owned());
                let stream = async_stream(slow);
                Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(stream)).unwrap()
            }
        }),
    )
}

/// Three events, `slow` apart in all.
fn async_stream(slow: Duration) -> impl futures_util::Stream<Item = Result<String, std::io::Error>> {
    futures_util::stream::unfold(0, move |i| async move {
        if i == 3 {
            return None;
        }
        tokio::time::sleep(slow / 3).await;
        Some((Ok(format!("data: {{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"part {i}\"}}}}\n\n")), i + 1))
    })
}

fn shared_with_account(up: std::net::SocketAddr) -> Arc<Shared> {
    let mut saved = Saved::default();
    let mut a = Account::new("claude-a".into(), "claude-a".into(), Provider::Claude);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("claude-a".into(), Credential { access: "pooled".into(), refresh: None, expires_at: Some(now() + 3600), account_id: None });
    Shared::new(saved, None, Upstreams::fake(&format!("http://{up}")), || {})
}

fn client(proxy: std::net::SocketAddr, authority: &Authority) -> reqwest::Client {
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::https(format!("http://{proxy}")).unwrap())
        .add_root_certificate(reqwest::Certificate::from_pem(authority.cert_pem.as_bytes()).unwrap())
        .build()
        .unwrap()
}

async fn ask(c: &reqwest::Client) -> Result<String, String> {
    let r = c
        .post("https://api.anthropic.com/v1/messages")
        .header("authorization", "Bearer theirs")
        .json(&json!({"model": "claude-opus-5-5", "stream": true, "messages": []}))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    r.text().await.map_err(|e| e.to_string())
}

#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_finishes_what_is_under_way_and_hands_the_rest_over() {
    let _env = ENV.lock().unwrap();
    let seen: Seen = Default::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    let app = fake(seen.clone(), Duration::from_millis(1500));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let old = shared_with_account(up);
    let authority = Arc::new(Authority::ephemeral());
    let proxy = intercept::serve(old.clone(), authority.clone(), 0, intercept::Who::Anyone).await.unwrap();

    // One under way when the upgrade comes.
    let first = tokio::spawn({
        let c = client(proxy, &authority);
        async move { ask(&c).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(old.drain.busy(), "the request isn't under way");
    old.drain.begin();
    // One that comes meanwhile: taken by nobody yet.
    let second = tokio::spawn({
        let c = client(proxy, &authority);
        async move { ask(&c).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished(), "answered before the new version took over");
    // The first runs to its end, whole.
    let text = first.await.unwrap().expect("the request under way was cut");
    assert!(text.contains("part 0") && text.contains("part 2"), "{text}");
    for _ in 0..50 {
        if !old.drain.busy() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!old.drain.busy());
    assert!(!second.is_finished());

    // The new version takes the socket over (here, in this process: the
    // listeners as they're handed to a copy's command) and answers what
    // waited.
    let mut copy_of = std::process::Command::new("/bin/true");
    assert!(old.drain.for_a_copy(&mut copy_of), "nothing handed over");
    let named = copy_of.get_envs().find(|(k, _)| *k == olo_token_pool::drain::LISTENERS_ENV).and_then(|(_, v)| v).expect("nothing named").to_str().unwrap().to_owned();
    // (Across the exec the old process's copy is gone; here, still in
    // this one, the new version gets one of its own.)
    let (port, fd) = named.split(',').find_map(|p| p.split_once('=')).unwrap();
    // SAFETY: dup of a descriptor the old version still owns.
    let copy = unsafe { libc::dup(fd.parse().unwrap()) };
    // SAFETY: this test alone uses the variable.
    unsafe { std::env::set_var(olo_token_pool::drain::LISTENERS_ENV, format!("{port}={copy}")) };
    let new = shared_with_account(up);
    let again = intercept::serve(new.clone(), authority.clone(), proxy.port(), intercept::Who::Anyone).await.unwrap();
    assert_eq!(again, proxy);
    let text = tokio::time::timeout(Duration::from_secs(10), second).await.expect("what waited wasn't answered").unwrap().expect("what waited failed");
    assert!(text.contains("part 2"), "{text}");
    assert_eq!(seen.lock().unwrap().as_slice(), ["pooled", "pooled"]);
}

/// A client turned off in the pool passes through on its own sign-in from
/// its next request, and back again, on the one connection it keeps open.
/// The connection is the test's own (a CONNECT, TLS, one HTTP/1 connection
/// for all three requests), and nothing reaches the network: through a
/// client of reqwest's it flaked under load (2026-11-28: its pool, finding
/// no connection idle for an instant, opened a second while the client was
/// turned off, which the proxy tunnelled to the provider's own host, and the
/// next request went out on that, to the real api.anthropic.com, answered
/// 401). `OLO_POOL_NO_TUNNEL` refuses any tunnel here.
#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn a_client_turned_off_passes_through_from_its_next_request() {
    use http_body_util::BodyExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    // (The variables' lock held all through: the proxy reads it as it
    // answers, never while another test sets one; Neon's review, #16.)
    let _env = ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: with the variables' lock held; no test here tunnels.
    unsafe { std::env::set_var("OLO_POOL_NO_TUNNEL", "1") };
    let seen: Seen = Default::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    let app = fake(seen.clone(), Duration::from_millis(30));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let shared = shared_with_account(up);
    let authority = Arc::new(Authority::ephemeral());
    let proxy = intercept::serve(shared.clone(), authority.clone(), 0, intercept::Who::Anyone).await.unwrap();
    // (All of it within half a minute: a handshake that broke never hangs
    // the test; Astra's review, #38.)
    tokio::time::timeout(Duration::from_secs(30), async move {
        // One client, one connection kept open between its requests.
        let mut tcp = tokio::net::TcpStream::connect(proxy).await.unwrap();
        tcp.write_all(b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n").await.unwrap();
        let mut reply = [0u8; 39];
        tcp.read_exact(&mut reply).await.unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&reply));
        let mut roots = rustls::RootCertStore::empty();
        use rustls::pki_types::pem::PemObject;
        roots.add(rustls::pki_types::CertificateDer::from_pem_slice(authority.cert_pem.as_bytes()).unwrap()).unwrap();
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(rustls::pki_types::ServerName::try_from("api.anthropic.com").unwrap(), tcp).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn);
        let body = json!({"model": "claude-opus-5-5", "stream": true, "messages": []}).to_string();
        let mut ask_on_it = async move || {
            let req = hyper::Request::post("/v1/messages")
                .header("host", "api.anthropic.com")
                .header("authorization", "Bearer theirs")
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(bytes::Bytes::from(body.clone())))
                .unwrap();
            // (The one connection idle again, its last answer done: then the next.)
            send.ready().await.unwrap();
            let r = send.send_request(req).await.unwrap();
            let status = r.status().as_u16();
            let text = String::from_utf8_lossy(&r.into_body().collect().await.unwrap().to_bytes()).into_owned();
            assert_eq!(status, 200, "{text}");
            text
        };
        ask_on_it().await;
        shared.set_paused(Provider::Claude, true);
        ask_on_it().await;
        shared.set_paused(Provider::Claude, false);
        assert!(ask_on_it().await.contains("part 2"));
        assert_eq!(seen.lock().unwrap().as_slice(), ["pooled", "theirs", "pooled"]);
    })
    .await
    .expect("the exchange through the proxy hung");
}

#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_that_never_comes_takes_connections_again() {
    // (The proxy reads the variables as it answers: never while another
    // test sets one.)
    let _env = ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen: Seen = Default::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    let app = fake(seen.clone(), Duration::from_millis(30));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let shared = shared_with_account(up);
    let authority = Arc::new(Authority::ephemeral());
    let proxy = intercept::serve(shared.clone(), authority.clone(), 0, intercept::Who::Anyone).await.unwrap();
    shared.drain.begin();
    let waiting = tokio::spawn({
        let c = client(proxy, &authority);
        async move { ask(&c).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    // The new version wouldn't start: the old takes them again.
    shared.drain.end();
    let text = tokio::time::timeout(Duration::from_secs(10), waiting).await.expect("not taken again").unwrap().unwrap();
    assert!(text.contains("part 2"));
}

/// Handed over to a new copy (`ui::hand_over`): the request under way
/// finishes whole in the old copy, while one that comes meanwhile is
/// answered by the new copy at once, long before the old has finished.
#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn a_new_copy_answers_at_once_while_the_old_finishes() {
    let _env = ENV.lock().unwrap();
    let seen: Seen = Default::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    let app = fake(seen.clone(), Duration::from_millis(3000));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let old = shared_with_account(up);
    let authority = Arc::new(Authority::ephemeral());
    let proxy = intercept::serve(old.clone(), authority.clone(), 0, intercept::Who::Anyone).await.unwrap();
    let first = tokio::spawn({
        let c = client(proxy, &authority);
        async move { ask(&c).await }
    });
    // (Under way once it is, never assumed of a pause; Astra's second
    // review, 2026-11-28, #48.)
    let began = std::time::Instant::now();
    while !old.drain.busy() {
        assert!(began.elapsed() < Duration::from_secs(10), "the request isn't under way");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The listening socket for a copy (in this test, the same process: a
    // descriptor of its own, as the copy inherits one), and the old retired.
    let named = old.drain.named().expect("nothing to hand over");
    let (port, fd) = named.split(',').find_map(|p| p.split_once('=')).unwrap();
    // SAFETY: dup of a descriptor the old copy owns.
    let copy = unsafe { libc::dup(fd.parse().unwrap()) };
    // SAFETY: this test alone uses the variable.
    unsafe { std::env::set_var(olo_token_pool::drain::LISTENERS_ENV, format!("{port}={copy}")) };
    old.drain.retire();
    let new = shared_with_account(up);
    let again = intercept::serve(new.clone(), authority.clone(), proxy.port(), intercept::Who::Anyone).await.unwrap();
    assert_eq!(again, proxy);

    // A new client now: the new copy takes it at once (the provider has
    // it), while the old still streams its own.
    let second = tokio::spawn({
        let c = client(proxy, &authority);
        async move { ask(&c).await }
    });
    let t = std::time::Instant::now();
    while seen.lock().unwrap().len() < 2 && t.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(seen.lock().unwrap().len(), 2, "the new copy didn't take it at once");
    assert!(!first.is_finished(), "the old copy's request ended before the new one began");
    assert_eq!((new.drain.under_way().0, old.drain.under_way().0), (1, 1), "each copy on its own request");
    let text = tokio::time::timeout(Duration::from_secs(10), second).await.expect("the new copy's request hung").unwrap().expect("the new copy didn't answer");
    assert!(text.contains("part 2"), "{text}");
    // The old copy's runs to its end, whole.
    let text = tokio::time::timeout(Duration::from_secs(10), first).await.expect("the old copy's request hung").unwrap().expect("the old copy's request was cut");
    assert!(text.contains("part 0") && text.contains("part 2"), "{text}");
    for _ in 0..50 {
        if !old.drain.busy() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!old.drain.busy(), "the old copy still thinks it's busy");
}

/// Two copies at once (the old finishing, the new answering) and a sign-in
/// due for both: renewed once, under the store's lock, the second reading
/// the first's renewal; the provider rotates refresh tokens and refuses
/// one used twice, as Claude's does, so renewing twice would sign it out.
#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn two_copies_renew_a_sign_in_once() {
    let _env = ENV.lock().unwrap();
    use olo_token_pool::store::Store;
    let renewals: Arc<Mutex<Vec<String>>> = Default::default();
    let used: Arc<Mutex<std::collections::HashSet<String>>> = Default::default();
    let app = Router::new().route(
        "/oauth",
        post({
            let (renewals, used) = (renewals.clone(), used.clone());
            move |body: axum::Json<serde_json::Value>| {
                let (renewals, used) = (renewals.clone(), used.clone());
                async move {
                    let token = body["refresh_token"].as_str().unwrap_or("").to_owned();
                    renewals.lock().unwrap().push(token.clone());
                    // (Slow enough for the other copy to be waiting.)
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    if !used.lock().unwrap().insert(token.clone()) {
                        return Response::builder().status(400).body(Body::from(r#"{"error":"invalid_grant"}"#)).unwrap();
                    }
                    let n = renewals.lock().unwrap().len();
                    Response::builder().body(Body::from(json!({"access_token": format!("fresh-{n}"), "refresh_token": format!("r{}", n + 1), "expires_in": 3600}).to_string())).unwrap()
                }
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let dir = test_dir::new("pool-");
    let dir = dir.path();
    // SAFETY: this test alone uses the variable.
    unsafe { std::env::set_var("OLO_POOL_KEYFILE", dir.join("key")) };
    let path = dir.join("pool.vault");
    let (store, mut saved) = Store::open_at(path.clone()).unwrap();
    let mut a = Account::new("claude-a".into(), "claude-a".into(), Provider::Claude);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("claude-a".into(), Credential { access: "old".into(), refresh: Some("r1".into()), expires_at: Some(now() + 30), account_id: None });
    store.save(&saved).unwrap();
    let up = Upstreams::fake(&format!("http://{up}"));

    let old = Shared::new(saved.clone(), Some(Store::open_at(path.clone()).unwrap().0), up.clone(), || {});
    old.drain.retire();
    // The new copy, handed the pipe by which it knows the old is still at
    // work.
    let new = successor(&old, || Shared::new(saved, Some(Store::open_at(path.clone()).unwrap().0), up, || {}));
    assert!(new.drain.overlapping() && old.drain.overlapping());

    // (Each its own task, as two processes' requests are.)
    let (o, n) = (old.clone(), new.clone());
    let a = tokio::spawn(async move { o.renewed("claude-a", Provider::Claude).await });
    let b = tokio::spawn(async move { n.renewed("claude-a", Provider::Claude).await });
    let both = tokio::time::timeout(HANG_GUARD, async { (a.await.unwrap(), b.await.unwrap()) }).await.expect("the renewals hung");
    let (a, b) = (both.0.expect("the old copy's renewal failed"), both.1.expect("the new copy's renewal failed"));
    assert_eq!(renewals.lock().unwrap().as_slice(), ["r1"], "renewed more than once");
    assert_eq!((a.access.as_str(), b.access.as_str()), ("fresh-1", "fresh-1"));
    // On disk, the renewal (with its rotated refresh token), whichever wrote it.
    let disk = store.read().unwrap();
    let c = &disk.credentials["claude-a"];
    assert_eq!((c.access.as_str(), c.refresh.as_deref()), ("fresh-1", Some("r2")));
    // The new copy's next save keeps it.
    tokio::task::block_in_place(|| new.keep(HANG_GUARD)).expect("the new copy should save the renewal");
    assert_eq!(store.read().unwrap().credentials["claude-a"].access, "fresh-1");
    // The old copy done (whatever becomes of its pid: olo-session's stays
    // for good, as the keeper), the new one is alone with the store.
    old.drain.finished();
    assert!(!new.drain.overlapping(), "the new copy still takes the old for one at work");
}

/// While two copies overlap, the save the new copy makes as it renews one
/// account (under the store's lock already) keeps another account's
/// sign-in the old copy renewed meanwhile: never the spent one written
/// back over it (Neon's third review, 2026-11-29, #4).
#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread")]
async fn a_renewals_save_keeps_another_copys_renewal() {
    let _env = ENV.lock().unwrap();
    use olo_token_pool::store::Store;
    let app = Router::new().route(
        "/oauth",
        post(move |body: axum::Json<serde_json::Value>| async move {
            let token = body["refresh_token"].as_str().unwrap_or("").to_owned();
            Response::builder().body(Body::from(json!({"access_token": format!("fresh-{token}"), "refresh_token": format!("{token}+"), "expires_in": 3600}).to_string())).unwrap()
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let dir = test_dir::new("pool-");
    let dir = dir.path();
    // SAFETY: the tests that use the variable hold ENV.
    unsafe { std::env::set_var("OLO_POOL_KEYFILE", dir.join("key")) };
    let path = dir.join("pool.vault");
    let (store, mut saved) = Store::open_at(path.clone()).unwrap();
    for id in ["claude-a", "claude-b"] {
        let mut a = Account::new(id.into(), id.into(), Provider::Claude);
        a.created = 1;
        saved.accounts.push(a);
        saved.credentials.insert(id.into(), Credential { access: format!("old-{id}"), refresh: Some(format!("r-{id}")), expires_at: Some(now() + 30), account_id: None });
    }
    store.save(&saved).unwrap();
    let up = Upstreams::fake(&format!("http://{up}"));
    let old = Shared::new(saved.clone(), Some(Store::open_at(path.clone()).unwrap().0), up.clone(), || {});
    old.drain.retire();
    let new = successor(&old, || Shared::new(saved, Some(Store::open_at(path.clone()).unwrap().0), up, || {}));
    assert!(new.drain.overlapping());
    // The old copy renews A: on disk, its refresh token rotated.
    old.renewed("claude-a", Provider::Claude).await.expect("the old copy's renewal");
    assert_eq!(store.read().unwrap().credentials["claude-a"].refresh.as_deref(), Some("r-claude-a+"));
    // The new copy renews B: its save keeps A's renewal.
    new.renewed("claude-b", Provider::Claude).await.expect("the new copy's renewal");
    let disk = store.read().unwrap();
    assert_eq!(disk.credentials["claude-a"].refresh.as_deref(), Some("r-claude-a+"), "the old copy's renewal written over with the spent token");
    assert_eq!(disk.credentials["claude-b"].refresh.as_deref(), Some("r-claude-b+"));
    old.drain.finished();
}

/// A copy from before the pipe names its pid: still known as one at work
/// while that process lives (the time it may take to finish at most).
#[ignore = "live: the Token Pool, real processes and sockets"]
#[test]
fn a_predecessor_from_before_the_pipe_is_known_by_its_pid() {
    let _env = ENV.lock().unwrap();
    // SAFETY: the tests that use the variable hold ENV.
    unsafe { std::env::set_var(olo_token_pool::drain::PREDECESSOR_ENV, std::process::id().to_string()) };
    assert!(olo_token_pool::drain::Drain::default().overlapping());
    assert!(std::env::var_os(olo_token_pool::drain::PREDECESSOR_ENV).is_none(), "left for the programs it starts");
    // One that is gone, or a name that says nothing: nobody.
    unsafe { std::env::set_var(olo_token_pool::drain::PREDECESSOR_ENV, "0") };
    assert!(!olo_token_pool::drain::Drain::default().overlapping());
    // A descriptor that isn't a pipe isn't taken for one (nor taken).
    let file = std::fs::File::open("/proc/self/stat").unwrap();
    unsafe { std::env::set_var(olo_token_pool::drain::FINISHING_ENV, std::os::fd::AsRawFd::as_raw_fd(&file).to_string()) };
    assert!(!olo_token_pool::drain::Drain::default().overlapping());
    assert!(file.metadata().is_ok(), "the descriptor was closed");
    assert!(std::env::var_os(olo_token_pool::drain::FINISHING_ENV).is_none());
}

/// While two copies overlap, sign-ins coming due together and the pool's
/// own saves never wait on each other for good. They did (Ben's pool,
/// 2026-11-18 02:00: every request hung until it was killed six hours
/// later): a renewal held the store's file lock and then wanted the
/// store itself, while a save or another request held the store and
/// waited for the file lock.
#[ignore = "live: the Token Pool, real processes and sockets"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renewals_and_saves_while_two_copies_overlap_dont_lock_each_other_out() {
    let _env = ENV.lock().unwrap();
    use olo_token_pool::store::Store;
    let renewals: Arc<Mutex<Vec<String>>> = Default::default();
    let app = Router::new().route(
        "/oauth",
        post({
            let renewals = renewals.clone();
            move |body: axum::Json<serde_json::Value>| {
                let renewals = renewals.clone();
                async move {
                    let token = body["refresh_token"].as_str().unwrap_or("").to_owned();
                    renewals.lock().unwrap().push(token.clone());
                    // (As long as a provider takes: saves and the other
                    // accounts' renewals come meanwhile.)
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Response::builder().body(Body::from(json!({"access_token": format!("fresh-{token}"), "refresh_token": format!("{token}-next"), "expires_in": 3600}).to_string())).unwrap()
                }
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let dir = test_dir::new("pool-");
    let dir = dir.path();
    // SAFETY: the tests that use the variable hold ENV.
    unsafe { std::env::set_var("OLO_POOL_KEYFILE", dir.join("key")) };
    let path = dir.join("pool.vault");
    let (store, mut saved) = Store::open_at(path.clone()).unwrap();
    let ids = ["claude-a", "claude-b", "claude-c", "claude-d"];
    for (i, id) in ids.iter().enumerate() {
        let mut a = Account::new((*id).into(), (*id).into(), Provider::Claude);
        a.created = 1 + i as i64;
        saved.accounts.push(a);
        saved.credentials.insert((*id).into(), Credential { access: "old".into(), refresh: Some(format!("r-{id}")), expires_at: Some(now() + 30), account_id: None });
    }
    store.save(&saved).unwrap();
    // The new copy, the one it took over from still finishing.
    let old = olo_token_pool::drain::Drain::default();
    old.retire();
    let new = {
        let fd = old.finishing().expect("a pipe");
        // SAFETY: the tests that use the variable hold ENV.
        unsafe { std::env::set_var(olo_token_pool::drain::FINISHING_ENV, std::os::fd::IntoRawFd::into_raw_fd(fd).to_string()) };
        Shared::new(saved, Some(Store::open_at(path.clone()).unwrap().0), Upstreams::fake(&format!("http://{up}")), || {})
    };
    assert!(new.drain.overlapping());

    // Every account due at once (their sign-ins were made together), and
    // the pool saving as it does after every request.
    let renewing: Vec<_> = ids
        .iter()
        .map(|id| {
            let (n, id) = (new.clone(), (*id).to_owned());
            tokio::spawn(async move { n.renewed(&id, Provider::Claude).await })
        })
        .collect();
    let saving = {
        let n = new.clone();
        tokio::task::spawn_blocking(move || {
            // (A flush is a save now: no waiting for more to come.)
            for _ in 0..40 {
                n.flush();
                std::thread::sleep(Duration::from_millis(25));
            }
        })
    };
    let all = tokio::time::timeout(HANG_GUARD, async {
        let mut got = Vec::new();
        for r in renewing {
            got.push(r.await.unwrap());
        }
        saving.await.unwrap();
        got
    })
    .await
    .expect("renewals and saves locked each other out");
    for (id, got) in ids.iter().zip(all) {
        assert_eq!(got.expect("a renewal failed").access, format!("fresh-r-{id}"));
    }
    assert_eq!(renewals.lock().unwrap().len(), ids.len(), "each renewed once");
    // And what was renewed is what's kept.
    tokio::task::block_in_place(|| new.keep(HANG_GUARD)).expect("the new copy should save all renewals");
    let disk = store.read().unwrap();
    for id in ids {
        assert_eq!(disk.credentials[id].access, format!("fresh-r-{id}"), "{id}");
    }
    // A request after it all is answered like any other.
    let again = tokio::time::timeout(HANG_GUARD, new.renewed("claude-a", Provider::Claude)).await.expect("the pool was left locked");
    assert_eq!(again.unwrap().access, "fresh-r-claude-a");
}
