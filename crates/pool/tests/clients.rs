//! The real clients through the pool's proxy, signed in with fake
//! subscriptions, against a fake provider: never a real account, and off
//! the network (`OLO_POOL_NO_TUNNEL`: any host but the providers' is
//! refused). Ignored unless asked for, with the client to run:
//!
//! ```text
//! CLAUDE_BIN=$(readlink -f ~/.local/bin/claude) CODEX_BIN=$(readlink -f ~/.local/bin/codex) \
//!   cargo test -p olo-token-pool --test clients -- --ignored --nocapture
//! ```

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use olo_sync::Mutex;
use std::{net::SocketAddr, path::Path, sync::Arc};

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

/// A Messages stream as Anthropic sends it, saying `text`.
fn claude_stream(text: &str) -> String {
    let events = [
        json!({"type": "message_start", "message": {"id": "msg_pool", "type": "message", "role": "assistant", "content": [], "model": "claude-opus-5-5", "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 12, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 6}}),
        json!({"type": "message_stop"}),
    ];
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

async fn serve(app: Router) -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the real Claude Code (CLAUDE_BIN)"]
async fn claude_code_on_its_subscription_through_the_proxy() {
    let Some(bin) = std::env::var_os("CLAUDE_BIN") else { panic!("set CLAUDE_BIN to Claude Code's binary") };
    // SAFETY: set before anything else in this test reads it.
    unsafe { std::env::set_var("OLO_POOL_NO_TUNNEL", "1") };
    // The fake Anthropic: who signed each model request in, and its betas.
    let seen: Arc<Mutex<Vec<(String, String)>>> = Default::default();
    let s2 = seen.clone();
    let fake = Router::new()
        .route(
            "/v1/messages",
            post(move |h: HeaderMap| {
                let seen = s2.clone();
                async move {
                    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                    seen.lock().unwrap().push((get("authorization"), get("anthropic-beta")));
                    Response::builder().header("content-type", "text/event-stream").body(Body::from(claude_stream("Hello from the pool."))).unwrap()
                }
            }),
        )
        .fallback(|| async { Response::builder().status(404).body(Body::from("{}")).unwrap() });
    let up = serve(fake).await;

    let mut saved = Saved::default();
    let mut a = Account::new("pooled".into(), "pooled".into(), Provider::Claude);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("pooled".into(), Credential { access: "pool-account-token".into(), refresh: None, expires_at: Some(now() + 3600), account_id: None });
    let shared = Shared::new(saved, None, Upstreams::fake(&format!("http://{up}")), || {});
    let dir = test_dir::new("olo-pool-claude-");
    let authority = Arc::new(Authority::ephemeral());
    let ca = dir.path().join("pool-ca.pem");
    std::fs::write(&ca, &authority.cert_pem).unwrap();
    let proxy = intercept::serve(shared.clone(), authority, 0, intercept::Who::Clients(olo_token_pool::peer::program)).await.unwrap();

    // Claude Code as the pool leaves it: its own subscription sign-in
    // (a fake one), the proxy and the pool's certificate in its settings.
    let config = dir.path().join("claude");
    let settings = json!({"env": {"HTTPS_PROXY": intercept::url(proxy.port()), "NODE_EXTRA_CA_CERTS": ca.display().to_string(), "NO_PROXY": "localhost,127.0.0.1,::1"}});
    write(&config.join("settings.json"), &settings.to_string());
    let creds = json!({"claudeAiOauth": {"accessToken": "their-own-token", "refreshToken": "their-refresh", "expiresAt": (now() + 3600) * 1000, "scopes": ["user:inference", "user:profile"], "subscriptionType": "max"}});
    write(&config.join(".credentials.json"), &creds.to_string());
    write(&dir.path().join("home/.claude.json"), &json!({"hasCompletedOnboarding": true}).to_string());

    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["-p", "Say hello.", "--output-format", "text"])
        .env_clear()
        .env("HOME", dir.path().join("home"))
        .env("CLAUDE_CONFIG_DIR", &config)
        .env("PATH", "/usr/bin:/bin")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output()).await.expect("Claude Code finished").unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("stdout: {stdout}\nstderr: {stderr}");
    let seen = seen.lock().unwrap().clone();
    println!("model requests: {seen:?}");
    assert!(stdout.contains("Hello from the pool."), "Claude Code didn't answer through the pool");
    // The pool's account signed its model requests in, not Claude Code's
    // own sign-in; and it ran as on a subscription (the OAuth beta its own).
    assert!(!seen.is_empty() && seen.iter().all(|(auth, _)| auth == "Bearer pool-account-token"), "{seen:?}");
    assert!(seen.iter().any(|(_, beta)| beta.contains("oauth-2025-04-20")), "{seen:?}");
}

/// An unsigned JWT with `claims` (Codex reads its sign-in's claims; the
/// fake provider checks nothing).
fn jwt(claims: serde_json::Value) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    format!("{}.{}.sig", B64.encode(br#"{"alg":"none","typ":"JWT"}"#), B64.encode(claims.to_string()))
}

/// A Responses stream as ChatGPT's Codex backend sends it, saying `text`.
fn codex_stream(text: &str) -> String {
    let events = [
        json!({"type": "response.created", "response": {"id": "resp_pool"}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "id": "msg_pool", "content": [{"type": "output_text", "text": text, "annotations": []}]}}),
        json!({"type": "response.completed", "response": {"id": "resp_pool", "usage": {"input_tokens": 10, "input_tokens_details": null, "output_tokens": 5, "output_tokens_details": null, "total_tokens": 15}}}),
    ];
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the real Codex (CODEX_BIN)"]
async fn codex_on_its_subscription_through_the_proxy() {
    let Some(bin) = std::env::var_os("CODEX_BIN") else { panic!("set CODEX_BIN to Codex's binary") };
    // SAFETY: set before anything else in this test reads it.
    unsafe { std::env::set_var("OLO_POOL_NO_TUNNEL", "1") };
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Default::default();
    let s2 = seen.clone();
    let fake = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |h: HeaderMap| {
                let seen = s2.clone();
                async move {
                    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                    seen.lock().unwrap().push(("/responses".into(), get("authorization"), get("chatgpt-account-id")));
                    Response::builder().header("content-type", "text/event-stream").body(Body::from(codex_stream("Hello from the pool."))).unwrap()
                }
            }),
        )
        // Which workspace a sign-in is, and where its backend is (Codex
        // asks before a turn), as ChatGPT answers for Codex's own.
        .route(
            "/backend-api/wham/accounts/check",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "accounts": [{"id": "their-account", "plan_type": "pro", "workspace_backend_origin": "https://chatgpt.com", "account_routing_override": "NO_CONSTRAINT"}],
                    "account_ordering": ["their-account"],
                    "default_account_id": "their-account",
                }))
            }),
        )
        .fallback(|uri: axum::http::Uri| async move {
            println!("fake: {uri} (not answered)");
            Response::builder().status(404).body(Body::from("{}")).unwrap()
        });
    let up = serve(fake).await;

    let mut saved = Saved::default();
    let mut a = Account::new("pooled".into(), "pooled".into(), Provider::Codex);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("pooled".into(), Credential { access: "pool-account-token".into(), refresh: None, expires_at: Some(now() + 3600), account_id: Some("pool-account".into()) });
    let shared = Shared::new(saved, None, Upstreams::fake(&format!("http://{up}")), || {});
    // With a 56-byte TMPDIR, Codex's 43-byte control socket suffix leaves
    // eight bytes for the slash, the prefix and six random characters.
    let dir = test_dir::new("c");
    let authority = Arc::new(Authority::ephemeral());
    // The system's roots and the pool's, as Codex's setting replaces the roots.
    let roots = ["/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt"].iter().find_map(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let bundle = dir.path().join("pool-ca-bundle.pem");
    std::fs::write(&bundle, format!("{roots}\n{}", authority.cert_pem)).unwrap();
    let proxy = intercept::serve(shared.clone(), authority, 0, intercept::Who::Clients(olo_token_pool::peer::program)).await.unwrap();

    // Codex as the pool leaves it: its own ChatGPT sign-in (a fake one), the
    // proxy and the bundle in the `.env` it reads as it starts.
    let home = dir.path().to_owned();
    write(&home.join(".env"), &format!("HTTPS_PROXY={}\nSSL_CERT_FILE={}\nNO_PROXY=localhost,127.0.0.1,::1\n", intercept::url(proxy.port()), bundle.display()));
    let auth =
        json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "pro", "chatgpt_account_id": "their-account", "chatgpt_user_id": "user-1"}, "email": "someone@example.com", "exp": now() + 3600});
    let tokens = json!({"id_token": jwt(auth.clone()), "access_token": jwt(auth), "refresh_token": "their-refresh", "account_id": "their-account"});
    write(&home.join("auth.json"), &json!({"OPENAI_API_KEY": null, "tokens": tokens, "last_refresh": chrono_now()}).to_string());
    write(&home.join("config.toml"), "model = \"gpt-5-codex\"\n");

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    // Its output goes to files, so a hang still says where it was.
    let (out_path, err_path) = (dir.path().join("stdout"), dir.path().join("stderr"));
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["exec", "--skip-git-repo-check", "Say hello."])
        .current_dir(&work)
        .env_clear()
        .env("HOME", dir.path())
        .env("CODEX_HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("RUST_LOG", std::env::var("CODEX_LOG").unwrap_or_else(|_| "warn".into()))
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(90), child.wait()).await;
    let (stdout, stderr) = (std::fs::read_to_string(&out_path).unwrap_or_default(), std::fs::read_to_string(&err_path).unwrap_or_default());
    let tail = |s: &str| s.lines().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
    println!("stdout: {}\nstderr: {}", tail(&stdout), tail(&stderr));
    assert!(done.is_ok(), "Codex didn't finish in 90 s");
    let seen = seen.lock().unwrap().clone();
    println!("model requests: {seen:?}");
    assert!(stdout.contains("Hello from the pool."), "Codex didn't answer through the pool");
    assert!(!seen.is_empty() && seen.iter().all(|(_, auth, acct)| auth == "Bearer pool-account-token" && acct == "pool-account"), "{seen:?}");
    // Its body comes compressed: the model is still seen.
    assert!(shared.pool.lock().unwrap().served.iter().any(|s| s.request.model == "gpt-5-codex"), "the pool didn't see Codex's model");
}

/// Now, as Codex writes its last refresh.
fn chrono_now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Stops Codex's daemon, and the updater it starts beside it, when the
/// test ends, however it ends.
struct StopDaemon(std::path::PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        if let Some(d) = olo_token_pool::codex_daemon::running() {
            let _ = olo_token_pool::codex_daemon::stop(&d);
        }
        let updater = std::fs::read(self.0.join("app-server-daemon/daemon-updater.pid")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        if let Some(pid) = updater.and_then(|v| v["pid"].as_i64()) {
            // Only the one this test's Codex started.
            let exe = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
            if exe.starts_with(self.0.parent().unwrap()) {
                // SAFETY: plain kill(2) of this test's own process.
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the real Codex (CODEX_BIN)"]
async fn codex_daemon_follows_the_pool() {
    use olo_token_pool::codex_daemon::{self, Control, Followed};
    let Some(bin) = std::env::var_os("CODEX_BIN") else { panic!("set CODEX_BIN to Codex's binary") };
    let dir = test_dir::new("c");
    let home = dir.path().to_owned();
    // SAFETY: set before anything else in this test reads them.
    unsafe {
        std::env::set_var("OLO_POOL_NO_TUNNEL", "1");
        std::env::set_var("CODEX_HOME", &home);
    }
    // ChatGPT's backend, slow to answer, so a turn is seen going.
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let s2 = seen.clone();
    let fake = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |h: HeaderMap| {
                let seen = s2.clone();
                async move {
                    seen.lock().unwrap().push(h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned());
                    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                    Response::builder().header("content-type", "text/event-stream").body(Body::from(codex_stream("Hello from the pool."))).unwrap()
                }
            }),
        )
        .route(
            "/backend-api/wham/accounts/check",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "accounts": [{"id": "their-account", "plan_type": "pro", "workspace_backend_origin": "https://chatgpt.com", "account_routing_override": "NO_CONSTRAINT"}],
                    "account_ordering": ["their-account"],
                    "default_account_id": "their-account",
                }))
            }),
        )
        .fallback(|| async { Response::builder().status(404).body(Body::from("{}")).unwrap() });
    let up = serve(fake).await;
    let mut saved = Saved::default();
    let mut a = Account::new("pooled".into(), "pooled".into(), Provider::Codex);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("pooled".into(), Credential { access: "pool-account-token".into(), refresh: None, expires_at: Some(now() + 3600), account_id: Some("pool-account".into()) });
    let shared = Shared::new(saved, None, Upstreams::fake(&format!("http://{up}")), || {});
    let authority = Arc::new(Authority::ephemeral());
    let roots = ["/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt"].iter().find_map(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let bundle = dir.path().join("pool-ca-bundle.pem");
    std::fs::write(&bundle, format!("{roots}\n{}", authority.cert_pem)).unwrap();
    let proxy = intercept::serve(shared.clone(), authority, 0, intercept::Who::Clients(olo_token_pool::peer::program)).await.unwrap();

    // Codex with its daemon started before the pool was turned on (its
    // proxy then one that goes nowhere, to keep it off the network).
    let dotenv = |proxy: &str| format!("HTTPS_PROXY={proxy}\nSSL_CERT_FILE={}\nNO_PROXY=localhost,127.0.0.1,::1\n", bundle.display());
    write(&home.join(".env"), &dotenv("http://127.0.0.1:9"));
    let auth =
        json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "pro", "chatgpt_account_id": "their-account", "chatgpt_user_id": "user-1"}, "email": "someone@example.com", "exp": now() + 3600});
    let tokens = json!({"id_token": jwt(auth.clone()), "access_token": jwt(auth), "refresh_token": "their-refresh", "account_id": "their-account"});
    write(&home.join("auth.json"), &json!({"OPENAI_API_KEY": null, "tokens": tokens, "last_refresh": chrono_now()}).to_string());
    write(&home.join("config.toml"), "model = \"gpt-5-codex\"\n");
    let work = dir.path().join("work");
    std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let _stop = StopDaemon(home.clone());
    let out = std::process::Command::new(&bin)
        .args(["app-server", "daemon", "start"])
        .current_dir(&work)
        .env_clear()
        .env("HOME", dir.path())
        .env("CODEX_HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", dir.path().join("tmp"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let old = codex_daemon::running().expect("Codex's daemon");
    assert!(!codex_daemon::stale(&old));
    assert_eq!(codex_daemon::follow().unwrap(), Followed::Current);

    // The pool turned on: its settings are newer than the daemon, which
    // is restarted.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    write(&home.join(".env"), &dotenv(&intercept::url(proxy.port())));
    assert!(codex_daemon::stale(&old));
    assert!(!codex_daemon::busy().unwrap());
    assert_eq!(codex_daemon::follow().unwrap(), Followed::Restarted(old.pid));

    // The new one goes through the pool; in the middle of a turn it's busy.
    let new = codex_daemon::running().expect("Codex's daemon again");
    assert_ne!(new.pid, old.pid);
    assert!(!codex_daemon::stale(&new));
    let work2 = work.clone();
    tokio::task::spawn_blocking(move || {
        let mut c = Control::open().unwrap();
        let t = c.call("thread/start", json!({"cwd": work2})).unwrap();
        let id = t["thread"]["id"].as_str().unwrap().to_owned();
        c.call("turn/start", json!({"threadId": id, "input": [{"type": "text", "text": "Say hello."}]})).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(codex_daemon::busy().unwrap(), "a turn going isn't busy");
        let threads = codex_daemon::threads().unwrap();
        assert!(threads.iter().any(|t| t.id == id && t.working && !t.waiting && t.cwd.as_deref() == Some(work2.as_path()) && t.title == "Say hello."), "{threads:?}");
        let done = c.wait_for("turn/completed", std::time::Duration::from_secs(60)).unwrap();
        println!("turn: {done}");
        assert!(!codex_daemon::busy().unwrap());
    })
    .await
    .unwrap();
    // What the Clients window shows of it, and its Restart.
    let shown = olo_token_pool::running::scan(proxy.port()).daemon.expect("the daemon, shown");
    assert_eq!(shown.pid, new.pid);
    assert!(!shown.stale && shown.version.as_deref().is_some_and(|v| v.starts_with("0.")), "{shown:?}");
    let again = tokio::task::spawn_blocking(codex_daemon::restart_now).await.unwrap().unwrap();
    assert_ne!(again, new.pid);
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|a| a == "Bearer pool-account-token"), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the real Antigravity (AGY_BIN)"]
async fn agy_on_its_subscription_through_the_proxy() {
    let bin: std::ffi::OsString = std::env::var_os("AGY_BIN")
        .or_else(|| std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join("agy")).find(|p| p.is_file()).map(std::ffi::OsString::from)))
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/bin/agy")).filter(|p| p.is_file()).map(std::ffi::OsString::from))
        .expect("AGY_BIN not set and `agy` not found on PATH or $HOME/.local/bin");
    // SAFETY: set before anything else in this test reads it.
    unsafe { std::env::set_var("OLO_POOL_NO_TUNNEL", "1") };
    // Record every generate request: (path, authorization, project) and every pass-through path.
    let gen_seen: Arc<Mutex<Vec<(String, String, String)>>> = Default::default();
    let other_seen: Arc<Mutex<Vec<String>>> = Default::default();
    let (gs, os) = (gen_seen.clone(), other_seen.clone());
    let reset_iso = chrono::DateTime::from_timestamp(now() + 3600, 0).unwrap().to_rfc3339();
    let r_avail = reset_iso.clone();
    let r_sum = reset_iso.clone();
    let fake = Router::new()
        .route(
            "/v1internal:loadCodeAssist",
            post({
                let os = os.clone();
                move |h: HeaderMap| {
                    let os = os.clone();
                    async move {
                        let auth = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                        os.lock().unwrap().push(format!("/v1internal:loadCodeAssist ({auth})"));
                        axum::Json(json!({
                            "cloudaicompanionProject": "their-project",
                            "currentTier": {"id": "g1-pro-tier", "name": "Google One AI Pro"},
                            "paidTier": {"id": "g1-pro-tier", "name": "Google One AI Pro"}
                        }))
                    }
                }
            }),
        )
        .route(
            "/v1internal:fetchAvailableModels",
            post({
                let os = os.clone();
                move || {
                    let (os, reset) = (os.clone(), r_avail.clone());
                    async move {
                        os.lock().unwrap().push("/v1internal:fetchAvailableModels".into());
                        axum::Json(json!({
                            "models": {
                                "gemini-4-neon-high": {
                                    "displayName": "Gemini 4 Neon",
                                    "model": "MODEL_PLACEHOLDER_M26",
                                    "recommended": true,
                                    "supportsImages": true,
                                    "supportsThinking": true,
                                    "maxTokens": 1048576,
                                    "maxOutputTokens": 65536,
                                    "quotaInfo": {"remainingFraction": 0.15, "resetTime": reset}
                                }
                            },
                            "defaultAgentModelId": "gemini-4-neon-high",
                            "agentModelSorts": [{
                                "displayName": "Recommended",
                                "groups": [{
                                    "displayName": "Gemini",
                                    "modelIds": ["gemini-4-neon-high"]
                                }]
                            }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/v1internal:retrieveUserQuotaSummary",
            post({
                let os = os.clone();
                move || {
                    let (os, reset) = (os.clone(), r_sum.clone());
                    async move {
                        os.lock().unwrap().push("/v1internal:retrieveUserQuotaSummary".into());
                        axum::Json(json!({
                            "buckets": [{
                                "bucketId": "g_neon:5h",
                                "displayName": "Gemini 4 Neon 5-hour",
                                "remainingFraction": 0.15,
                                "resetTime": reset,
                                "models": ["gemini-4-neon-high"]
                            }]
                        }))
                    }
                }
            }),
        )
        .route("/v1internal:fetchAdminControls", post(|| async { axum::Json(json!({})) }))
        .route("/v1internal:fetchUserInfo", post(|| async { axum::Json(json!({"email": "sandbox@example.com"})) }))
        .route("/v1internal:listExperiments", post(|| async { axum::Json(json!({})) }))
        .route("/v1internal:writeTrajectoryAcls", post(|| async { axum::Json(json!({})) }))
        .route("/v1internal:countTokens", post(|| async { axum::Json(json!({"totalTokens": 5})) }))
        .route(
            "/v1internal:streamGenerateContent",
            post({
                let gs = gs.clone();
                move |h: HeaderMap, body: axum::body::Bytes| {
                    let gs = gs.clone();
                    async move {
                        let auth = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                        let proj = v["project"].as_str().unwrap_or("").to_owned();
                        gs.lock().unwrap().push(("/v1internal:streamGenerateContent".into(), auth, proj));
                        let ev1 = json!({
                            "response": {
                                "candidates": [{
                                    "content": {"role": "model", "parts": [{"text": "Hello from the pool."}]},
                                    "finishReason": "STOP",
                                    "index": 0
                                }],
                                "usageMetadata": {
                                    "promptTokenCount": 11,
                                    "candidatesTokenCount": 4,
                                    "thoughtsTokenCount": 2,
                                    "totalTokenCount": 17
                                }
                            }
                        });
                        Response::builder().header("content-type", "text/event-stream").body(Body::from(format!("data: {ev1}\n\n"))).unwrap()
                    }
                }
            }),
        )
        .route(
            "/v1internal:generateContent",
            post(move |h: HeaderMap, body: axum::body::Bytes| {
                let gs = gs.clone();
                async move {
                    let auth = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let proj = v["project"].as_str().unwrap_or("").to_owned();
                    gs.lock().unwrap().push(("/v1internal:generateContent".into(), auth, proj));
                    axum::Json(json!({
                        "response": {
                            "candidates": [{
                                "content": {"role": "model", "parts": [{"text": "Hello from the pool."}]},
                                "finishReason": "STOP",
                                "index": 0
                            }],
                            "usageMetadata": {"promptTokenCount": 11, "candidatesTokenCount": 4, "thoughtsTokenCount": 2, "totalTokenCount": 17}
                        }
                    }))
                }
            }),
        )
        .fallback(|uri: axum::http::Uri| async move {
            println!("fake agy upstream (unhandled): {uri}");
            Response::builder().status(404).body(Body::from("{}")).unwrap()
        });
    let up = serve(fake).await;

    let mut saved = Saved::default();
    let mut a = Account::new("agy-pool-1".into(), "Google One".into(), Provider::Antigravity);
    a.created = 1;
    saved.accounts.push(a);
    saved.credentials.insert("agy-pool-1".into(), Credential { access: "pool-agy-token".into(), refresh: None, expires_at: Some(now() + 3600), account_id: Some("pool-project".into()) });
    let mut b = Account::new("agy-pool-2".into(), "Backup".into(), Provider::Antigravity);
    b.created = 2;
    saved.accounts.push(b);
    saved.credentials.insert("agy-pool-2".into(), Credential { access: "pool-agy-token-2".into(), refresh: None, expires_at: Some(now() + 3600), account_id: Some("pool-project-2".into()) });
    let shared = Shared::new(saved, None, Upstreams::fake(&format!("http://{up}")), || {});

    let dir = test_dir::new("olo-pool-agy-");
    let authority = Arc::new(Authority::ephemeral());
    let ca = dir.path().join("pool-ca.pem");
    std::fs::write(&ca, &authority.cert_pem).unwrap();
    let proxy_clients = intercept::serve(shared.clone(), authority.clone(), 0, intercept::Who::Clients(olo_token_pool::peer::program)).await.unwrap();

    // Fake agy OAuth token inside isolated sandbox HOME.
    let home = dir.path().join("home");
    let expiry = chrono::DateTime::from_timestamp(now() + 3600, 0).unwrap().to_rfc3339();
    let token_json = json!({
        "token": {
            "access_token": "their-own-agy-token",
            "token_type": "Bearer",
            "refresh_token": "their-own-refresh",
            "expiry": expiry,
            "expires_in": 3599
        },
        "auth_method": "consumer",
        "id_token_email": "sandbox@example.com"
    });
    write(&home.join(".gemini/antigravity-cli/antigravity-oauth-token"), &token_json.to_string());
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    // 1. Direct `Who::Clients` check: proves `/proc` peer detection identifies
    //    the real `agy` ELF binary as `Provider::Antigravity` AND `AGY_CA_CERT`
    //    trusts our real `Authority` certificate with zero TLS errors.
    let mut probe_cmd = tokio::process::Command::new(&bin);
    probe_cmd
        .args(["models"])
        .current_dir(&work)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("DBUS_SESSION_BUS_ADDRESS", olo_token_pool::import::no_bus_address(&home))
        .env("HTTPS_PROXY", intercept::url(proxy_clients.port()))
        .env("AGY_CA_CERT", &ca)
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let p_out = tokio::time::timeout(std::time::Duration::from_secs(30), probe_cmd.output()).await.expect("agy peer probe finished").unwrap();
    let seen_probe = other_seen.lock().unwrap().clone();
    println!("Who::Clients probe status={}\npass-through seen: {seen_probe:?}\nstderr: {}", p_out.status, String::from_utf8_lossy(&p_out.stderr));
    assert!(
        seen_probe.iter().any(|s| s.contains("/v1internal:loadCodeAssist"))
            && seen_probe.iter().any(|s| s.contains("/v1internal:retrieveUserQuotaSummary"))
            && seen_probe.iter().any(|s| s.contains("/v1internal:fetchAvailableModels")),
        "agy did not reach Cloud Code endpoints through Who::Clients proxy: {seen_probe:?}"
    );

    // 2. Full offline E2E (`agy models` + `agy -p`): `agy`'s eligibility check
    //    also requests `https://www.googleapis.com/oauth2/v2/userinfo` (which
    //    production `intercept` tunnels directly to Google). Keep `OLO_POOL_NO_TUNNEL=1`
    //    so zero real network calls occur, and use a test-only CONNECT dispatcher
    //    that answers `www.googleapis.com` locally while forwarding Cloud Code hosts
    //    verbatim to `intercept::serve`.
    let proxy_any = intercept::serve(shared.clone(), authority.clone(), 0, intercept::Who::Anyone).await.unwrap();
    let (ui_ca_pem, ui_server_cfg) = fake_userinfo_tls();
    let combined_ca = dir.path().join("pool-ca-with-test-userinfo.pem");
    std::fs::write(&combined_ca, format!("{}\n{ui_ca_pem}", authority.cert_pem)).unwrap();
    let test_proxy = serve_agy_test_dispatcher(proxy_any, ui_server_cfg).await;

    let mut models_cmd = tokio::process::Command::new(&bin);
    models_cmd
        .args(["models"])
        .current_dir(&work)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("DBUS_SESSION_BUS_ADDRESS", olo_token_pool::import::no_bus_address(&home))
        .env("HTTPS_PROXY", format!("http://{test_proxy}"))
        .env("AGY_CA_CERT", &combined_ca)
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let m_out = tokio::time::timeout(std::time::Duration::from_secs(30), models_cmd.output()).await.expect("agy models finished").unwrap();
    let m_stdout = String::from_utf8_lossy(&m_out.stdout);
    println!("agy models status={}\nstdout: {m_stdout}\nstderr: {}", m_out.status, String::from_utf8_lossy(&m_out.stderr));
    assert!(m_out.status.success(), "agy models failed: {}", String::from_utf8_lossy(&m_out.stderr));
    assert!(m_stdout.contains("gemini-4-neon-high") || m_stdout.contains("Gemini 4 Neon"), "agy models did not list fake model: {m_stdout}");

    // 3. Run `agy -p "Say hello."` through the proxy: verifies pooled OAuth token
    //    swap, `"project"` body rewrite, SSE streaming, and usage accounting!
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(["-p", "Say hello.", "--output-format", "text", "--model", "gemini-4-neon-high", "--print-timeout", "30s"])
        .current_dir(&work)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("DBUS_SESSION_BUS_ADDRESS", olo_token_pool::import::no_bus_address(&home))
        .env("HTTPS_PROXY", format!("http://{test_proxy}"))
        .env("AGY_CA_CERT", &combined_ca)
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(45), cmd.output()).await.expect("agy print finished").unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("agy -p status={}\nstdout: {stdout}\nstderr: {stderr}", out.status);
    assert!(out.status.success(), "agy -p exited non-zero ({}): {stderr}", out.status);
    let seen = gen_seen.lock().unwrap().clone();
    println!("agy model requests: {seen:?}");
    assert!(stdout.contains("Hello from the pool."), "agy didn't answer through the pool");
    assert!(!seen.is_empty() && seen.iter().all(|(_, auth, proj)| auth == "Bearer pool-agy-token" && proj == "pool-project"), "unexpected model requests: {seen:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !shared.snapshot().open.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let snap = shared.snapshot();
    let a = snap.account("agy-pool-1").unwrap();
    assert_eq!((a.total.requests, a.total.input_tokens, a.total.output_tokens), (seen.len() as u64, 11 * seen.len() as u64, 6 * seen.len() as u64));
}

/// Test-only ephemeral CA + TLS server config for `www.googleapis.com` so the
/// offline `agy` E2E test answers `/oauth2/v2/userinfo` with zero network I/O.
fn fake_userinfo_tls() -> (String, Arc<rustls::ServerConfig>) {
    use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Olo Test Userinfo CA");
    ca_p.distinguished_name = dn;
    ca_p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca_p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let ca_cert = ca_p.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_p, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_p = CertificateParams::new(vec!["www.googleapis.com".to_owned()]).unwrap();
    leaf_p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf_p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf_p.signed_by(&leaf_key, &issuer).unwrap();
    let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone(), ca_cert.der().clone()];
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let priv_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(chain, priv_key).unwrap();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    (ca_cert.pem(), Arc::new(cfg))
}

/// Test-only CONNECT proxy: serves `www.googleapis.com` locally, forwards Cloud
/// Code hosts verbatim to `pool_proxy`, and rejects all other hosts (403).
async fn serve_agy_test_dispatcher(pool_proxy: SocketAddr, userinfo_tls: Arc<rustls::ServerConfig>) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let ui_tls = userinfo_tls.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let end = loop {
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                    let Ok(n @ 1..) = client.read(&mut tmp).await else { return };
                    buf.extend_from_slice(&tmp[..n]);
                };
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let target = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                let host = target.split(':').next().unwrap_or("");
                if host == "www.googleapis.com" {
                    let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                    let Ok(mut tls) = tokio_rustls::TlsAcceptor::from(ui_tls).accept(client).await else { return };
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n @ 1..) = tls.read(&mut tmp).await else { return };
                        req.extend_from_slice(&tmp[..n]);
                    }
                    let body = r#"{"id":"123456","email":"sandbox@example.com","verified_email":true}"#;
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                } else if matches!(host, "daily-cloudcode-pa.googleapis.com" | "cloudcode-pa.googleapis.com") {
                    let Ok(mut up) = tokio::net::TcpStream::connect(pool_proxy).await else { return };
                    if up.write_all(&buf).await.is_err() {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
                } else {
                    println!("test dispatcher blocked host: {host}");
                    let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                }
            });
        }
    });
    addr
}
