//! A sign-in made in the browser (`websignin`), whole, against a made-up
//! provider that does what the real ones do: its sign-in page sends the
//! browser back to the port on loopback with a code, and its token
//! address gives the sign-in for that code only where the verifier is the
//! one the page's challenge was made from.

use std::{
    io::{Read as _, Write as _},
    net::TcpStream,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use olo_token_pool::{
    model::Provider,
    signin::Cancel,
    upstream::Upstreams,
    websignin::{self, Ended, Flow, ManualFlow, Pages, Words},
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// What the made-up provider was asked: its page's query, and each token
/// request's content type and body.
#[derive(Default)]
struct Seen {
    page: Vec<(String, String)>,
    tokens: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<Seen>>;

fn jwt(claims: Value) -> String {
    format!("{}.{}.sig", URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#), URL_SAFE_NO_PAD.encode(claims.to_string()))
}

/// The provider: `/authorize` (the page: straight back with a code, as
/// one already signed in there is sent), `/oauth` (the code's exchange,
/// Claude's JSON or Codex's form) and Claude's profile.
fn provider(seen: Shared) -> Router {
    let page = |State(seen): State<Shared>, Query(q): Query<Vec<(String, String)>>| async move {
        let of = |k: &str| q.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
        let back = format!("{}?code=the-code&state={}", of("redirect_uri"), of("state"));
        seen.lock().unwrap().page = q;
        (StatusCode::FOUND, [(header::LOCATION, back)])
    };
    let token = |State(seen): State<Shared>, headers: HeaderMap, body: Bytes| async move {
        let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
        let asked: Value = if kind.starts_with("application/json") {
            serde_json::from_slice(&body).unwrap()
        } else {
            // (A form: decoded as a server decodes one.)
            let decode = |s: &str| {
                let b = s.replace('+', " ");
                let mut out = Vec::new();
                let mut it = b.bytes();
                while let Some(c) = it.next() {
                    if c == b'%' {
                        let hex: Vec<u8> = it.by_ref().take(2).collect();
                        out.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
                    } else {
                        out.push(c);
                    }
                }
                String::from_utf8(out).unwrap()
            };
            Value::Object(String::from_utf8_lossy(&body).split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (decode(k), Value::String(decode(v)))).collect())
        };
        let (challenge, redirect) = {
            let s = seen.lock().unwrap();
            let of = |k: &str| s.page.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
            (of("code_challenge"), of("redirect_uri"))
        };
        seen.lock().unwrap().tokens.push((kind.clone(), asked.clone()));
        // The code, for the page it came from, by whoever began it.
        let verified = URL_SAFE_NO_PAD.encode(Sha256::digest(asked["code_verifier"].as_str().unwrap_or_default().as_bytes())) == challenge;
        if asked["grant_type"] != "authorization_code" || asked["code"] != "the-code" || asked["redirect_uri"] != redirect.as_str() || !verified {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_grant", "error_description": "Invalid 'code' in request."}))).into_response();
        }
        if kind.starts_with("application/json") {
            axum::Json(json!({
                "access_token": "claude-access", "refresh_token": "claude-refresh", "expires_in": 28800, "scope": "user:inference",
                "account": {"uuid": "acc-uuid", "email_address": "pat@example.com"}, "organization": {"uuid": "org-uuid", "name": "Pat"}
            }))
            .into_response()
        } else {
            let id = jwt(json!({"email": "sam@example.com", "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1", "chatgpt_plan_type": "pro"}}));
            axum::Json(json!({"id_token": id, "access_token": jwt(json!({"exp": 2_000_000_000i64})), "refresh_token": "codex-refresh"})).into_response()
        }
    };
    Router::new()
        .route("/authorize", get(page))
        .route("/oauth", post(token))
        .route("/api/oauth/profile", get(|| async { axum::Json(json!({"account": {"email": "pat@example.com"}, "organization": {"uuid": "org-uuid", "organization_type": "claude_max"}})) }))
        .with_state(seen)
}

/// The provider served on a port of its own: its address, and what it is
/// asked.
fn served() -> (String, Shared, tokio::runtime::Runtime) {
    let seen = Shared::default();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = provider(seen.clone());
    rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen, rt)
}

/// A GET as a browser makes one (no redirect followed): the status, where
/// it sends the browser, and the page.
fn browse(url: &str) -> (u16, Option<String>, String) {
    let rest = url.strip_prefix("http://").expect("a plain address");
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    let host = host.replace("localhost", "127.0.0.1");
    let mut conn = TcpStream::connect(&host).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = conn.read_to_string(&mut answer);
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let location = head.lines().find_map(|l| l.split_once(": ").filter(|(k, _)| k.eq_ignore_ascii_case("location")).map(|(_, v)| v.trim().to_owned()));
    (status, location, body.to_owned())
}

/// A port nothing has, for Codex's (its own, 1455, may be anyone's on the
/// computer the tests run on).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

/// Claude's, as the person meets it: the page opened with their email in
/// it and Claude Code's own id and scopes, a page of an earlier sign-in
/// coming back first and leaving this one waited for, then this one's;
/// its code exchanged as Claude Code does (JSON, with the state, by the
/// verifier of the page's challenge) into a sign-in the pool can renew,
/// with who it is and its plan. A wrong challenge, shape or address
/// would leave every separate Claude sign-in refused by the provider.
#[test]
fn claude_signs_in_through_the_browser() {
    let (base, seen, _rt) = served();
    let pages = Pages { claude: format!("{base}/authorize"), codex: format!("{base}/authorize"), codex_port: free_port(), ..Pages::default() };
    let pages_said = Arc::new(Mutex::new(Vec::new()));
    let said = pages_said.clone();
    let found = websignin::sign_in_at(Provider::Claude, Some("pat@example.com"), &Cancel::default(), soon(), &Words::default(), &pages, &Upstreams::fake(&base), move |url| {
        let url = url.to_owned();
        std::thread::spawn(move || {
            let (status, back, _) = browse(&url);
            assert_eq!(status, 302);
            let back = back.expect("the page sends the browser back");
            // (An earlier sign-in's page, come back late: refused, and
            // this one still waited for.)
            let stale = format!("{}?code=another&state=not-this-one", back.split('?').next().unwrap());
            said.lock().unwrap().push(browse(&stale));
            said.lock().unwrap().push(browse(&back));
        });
        Ok(())
    })
    .expect("signed in");
    assert_eq!((found.provider, found.email.as_deref(), found.plan.as_deref(), found.org.as_deref()), (Provider::Claude, Some("pat@example.com"), Some("max"), Some("org-uuid")));
    assert_eq!((found.credential.access.as_str(), found.credential.refresh.as_deref()), ("claude-access", Some("claude-refresh")));
    assert!(found.credential.expires_at.is_some_and(|t| t > olo_token_pool::model::now() + 28_000), "when it runs out isn't known");
    let s = seen.lock().unwrap();
    let of = |k: &str| s.page.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or_default();
    assert_eq!((of("client_id"), of("response_type"), of("code"), of("code_challenge_method"), of("login_hint")), ("9d1c250a-e61b-44d9-88ed-5944d1962f5e", "code", "true", "S256", "pat@example.com"));
    assert!(of("scope").split(' ').any(|scope| scope == "user:inference") && of("redirect_uri").starts_with("http://localhost:") && of("redirect_uri").ends_with("/callback"), "{:?}", s.page);
    let (kind, asked) = &s.tokens[0];
    assert!(kind.starts_with("application/json") && asked["state"] == of("state") && asked["client_id"] == of("client_id"), "{asked}");
    let said = pages_said.lock().unwrap();
    assert_eq!(said[0].0, 400, "an earlier sign-in's page was let through");
    assert!(said[1].0 == 200 && said[1].2.contains("Signed in"), "{:?}", said[1]);
}

/// Codex's: its page opened as Codex's own client opens it (no email: it
/// sends none), coming back to the one port its provider lets through,
/// its code exchanged as a form, and who it is read from the sign-in
/// itself.
#[test]
fn codex_signs_in_through_the_browser() {
    let (base, seen, _rt) = served();
    let pages = Pages { claude: format!("{base}/authorize"), codex: format!("{base}/authorize"), codex_port: free_port(), ..Pages::default() };
    let found = websignin::sign_in_at(Provider::Codex, Some("sam@example.com"), &Cancel::default(), soon(), &Words::default(), &pages, &Upstreams::fake(&base), |url| {
        let url = url.to_owned();
        std::thread::spawn(move || {
            let (_, back, _) = browse(&url);
            browse(&back.expect("the page sends the browser back"));
        });
        Ok(())
    })
    .expect("signed in");
    assert_eq!((found.email.as_deref(), found.plan.as_deref(), found.credential.account_id.as_deref()), (Some("sam@example.com"), Some("pro"), Some("acct-1")));
    assert_eq!((found.credential.refresh.as_deref(), found.credential.expires_at), (Some("codex-refresh"), Some(2_000_000_000)));
    let s = seen.lock().unwrap();
    let of = |k: &str| s.page.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!((of("client_id"), of("originator"), of("login_hint")), (Some("app_EMoamEEZ73f0CkXaXp7hrann"), Some("codex_cli_rs"), None));
    assert_eq!(of("redirect_uri"), Some(format!("http://127.0.0.1:{}/auth/callback", pages.codex_port).as_str()));
    assert!(s.tokens[0].0.starts_with("application/x-www-form-urlencoded") && s.tokens[0].1["client_id"] == "app_EMoamEEZ73f0CkXaXp7hrann", "{:?}", s.tokens[0]);
}

/// One given up lets its port go at once: Cancel Sign-In ends the wait
/// (not its ten minutes), a sign-in declined in the browser says so, and
/// one begun while another waits on Codex's port (in another window)
/// takes the port from it. The port kept by a wait nobody watches would
/// refuse every Codex sign-in after it.
#[test]
fn a_sign_in_given_up_lets_its_port_go() {
    let (base, _seen, _rt) = served();
    let pages = Pages { claude: format!("{base}/authorize"), codex: format!("{base}/authorize"), codex_port: free_port(), ..Pages::default() };
    let up = Upstreams::fake(&base);
    let far = Instant::now() + Duration::from_secs(600);

    // Cancelled.
    let cancel = Arc::new(Cancel::default());
    let flow = Flow::begin(Provider::Codex, None, &pages).unwrap();
    let (c, began) = (cancel.clone(), Instant::now());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        c.cancel();
    });
    assert_eq!(flow.finish(&cancel, far, &up, &Words::default()).err(), Some(Ended::Cancelled));
    assert!(began.elapsed() < Duration::from_secs(5), "Cancel waited {:?}", began.elapsed());

    // The browser shows the translated reason as text. The service
    // still gets the original refusal and can recognize it.
    let flow = Flow::begin(Provider::Codex, None, &pages).expect("the port is free again");
    let state = flow.url().split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned();
    let back = format!("http://127.0.0.1:{}/auth/callback?error=access_denied&state={state}", pages.codex_port);
    let browser = std::thread::spawn(move || browse(&back));
    let words = Words {
        reason: |why| {
            assert!(why.contains("declined"));
            "Anmeldung bei <Codex> abgelehnt.".to_owned()
        },
        ..Words::default()
    };
    let answer = flow.finish(&Cancel::default(), soon(), &up, &words);
    assert!(matches!(answer, Err(Ended::Failed(why)) if why.contains("declined")));
    let (status, _, page) = browser.join().unwrap();
    assert_eq!(status, 200);
    assert!(page.contains("Anmeldung bei &lt;Codex&gt; abgelehnt."));
    assert!(!page.contains("declined") && !page.contains(&state));

    // Another begun while one waits: the port is the new one's.
    let first = Flow::begin(Provider::Codex, None, &pages).unwrap();
    let (u, w) = (up.clone(), Words::default());
    let waiting = std::thread::spawn(move || first.finish(&Cancel::default(), far, &u, &w).err());
    let second = Flow::begin(Provider::Codex, None, &pages).expect("the port taken over");
    assert!(matches!(waiting.join().unwrap(), Some(Ended::Failed(why)) if why.contains("took this one’s place")));
    drop(second);
}

/// Claude's manual link/code sign-in: uses Anthropic's manual redirect URI
/// without opening a browser or binding a local port, rejects a stale state
/// or declined callback while keeping the flow intact for retry, and
/// exchanges both `code#state` (Anthropic's copy button format) and a full
/// callback URL against PKCE verification.
#[test]
fn claude_manual_sign_in_exchanges_code_and_rejects_bad_state() {
    let (base, seen, _rt) = served();
    let pages = Pages { claude: format!("{base}/authorize"), codex: format!("{base}/authorize"), codex_port: free_port(), ..Pages::default() };
    let up = Upstreams::fake(&base);
    let flow = ManualFlow::begin(Provider::Claude, Some("pat@example.com"), &pages).unwrap();
    let (status, back, _) = browse(flow.url());
    assert_eq!(status, 302);
    let back = back.expect("redirect back with code");
    assert!(back.starts_with(&format!("{}?", pages.claude_manual_redirect)), "{back}");
    let state = back.split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned();

    // Wrong state is rejected without consuming the flow.
    assert!(flow.exchange("the-code#wrong-state", &up).unwrap_err().contains("different sign-in link"));
    // Declined callback URL surfaces the provider's denial clearly.
    let declined = format!("{}?error=access_denied&state={state}", pages.claude_manual_redirect);
    assert!(flow.exchange(&declined, &up).unwrap_err().contains("declined"));
    // Empty or multi-word accidental paste is rejected cleanly before hitting upstream.
    assert!(flow.exchange("   ", &up).is_err());
    assert!(flow.exchange("not a code at all", &up).is_err());

    // Anthropic's `code#state` paste succeeds with PKCE + manual redirect URI.
    let found = flow.exchange(&format!("the-code#{state}"), &up).expect("exchanged code#state");
    assert_eq!((found.provider, found.email.as_deref(), found.plan.as_deref()), (Provider::Claude, Some("pat@example.com"), Some("max")));
    assert_eq!(seen.lock().unwrap().tokens.last().unwrap().1["redirect_uri"], pages.claude_manual_redirect);

    // Pasting the full callback URL or raw code also succeeds.
    assert!(flow.exchange(&back, &up).is_ok());
    assert!(flow.exchange("the-code", &up).is_ok());
}

/// Codex's manual link/code sign-in: binds NO local port (succeeding even
/// when Codex's callback port is already held by another process), accepts
/// either the redirected `http://127.0.0.1:<port>/auth/callback?…` URL or
/// the raw code, and rejects a mismatched state before exchanging.
#[test]
fn codex_manual_sign_in_needs_no_port_and_accepts_callback_url() {
    let (base, seen, _rt) = served();
    // Hold the callback port intentionally to prove ManualFlow never binds it.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let held_port = occupied.local_addr().unwrap().port();
    let pages = Pages { claude: format!("{base}/authorize"), codex: format!("{base}/authorize"), codex_port: held_port, ..Pages::default() };
    let up = Upstreams::fake(&base);

    let flow = ManualFlow::begin(Provider::Codex, Some("sam@example.com"), &pages).expect("manual flow must not fail when callback port is busy");
    let (status, back, _) = browse(flow.url());
    assert_eq!(status, 302);
    let back = back.expect("redirect back with code");
    assert!(back.starts_with(&format!("http://127.0.0.1:{held_port}/auth/callback?")), "{back}");

    // Mismatched state in a pasted callback URL is rejected cleanly.
    let wrong_url = format!("http://127.0.0.1:{held_port}/auth/callback?code=the-code&state=other");
    assert!(flow.exchange(&wrong_url, &up).unwrap_err().contains("different sign-in link"));

    // Pasting the full callback URL exchanges with PKCE and yields the account.
    let found = flow.exchange(&back, &up).expect("exchanged callback url");
    assert_eq!((found.provider, found.email.as_deref(), found.plan.as_deref(), found.credential.account_id.as_deref()), (Provider::Codex, Some("sam@example.com"), Some("pro"), Some("acct-1")));
    assert_eq!(seen.lock().unwrap().tokens.last().unwrap().1["redirect_uri"], format!("http://127.0.0.1:{held_port}/auth/callback"));
    drop(occupied);
}
