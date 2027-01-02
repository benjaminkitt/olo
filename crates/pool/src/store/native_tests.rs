//! Each case runs against an empty pool in its own process. Compare
//! sign-ins without putting the records in the test's failure output.
use super::*;
#[path = "add_account_tests.rs"]
mod add_account_tests;
#[path = "return_tests.rs"]
mod return_tests;
#[path = "writer_tests.rs"]
mod writer_tests;
use crate::{
    host::{Ask, answer},
    model::Credential,
    ownership::{self, managed::Run, native::{Account as Target, Failure}},
};
use serde_json::{Value, json};

fn pool() -> Arc<Shared> {
    pool_with_listener(&std::net::TcpListener::bind("127.0.0.1:0").unwrap())
}

fn pool_with_listener(listener: &std::net::TcpListener) -> Arc<Shared> {
    let store = fixture("default");
    let mut saved = Saved::default();
    saved.accounts.push(Account::new("sam".into(), "sam".into(), Provider::Codex));
    saved.credentials.insert("sam".into(), Credential {
        access: "fictional parked access".into(), refresh: Some("fictional parked refresh".into()), expires_at: None, account_id: None,
    });
    store.save(&saved).unwrap();
    crate::clients::require_accounts(true).unwrap();
    let row = json!({"mode": "account_pool", "generation": 3, "parked":[]});
    let mut doc = json!({"programs":{"agy":row, "claude":row, "codex":row}});
    doc["programs"]["codex"]["parked"] = json!(["sam"]);
    store.write_ownership(&serde_json::to_vec(&doc).unwrap()).unwrap();
    open_at(store, saved, listener)
}

fn open(store: Store, saved: Saved) -> Arc<Shared> {
    open_at(store, saved, &std::net::TcpListener::bind("127.0.0.1:0").unwrap())
}

fn open_at(store: Store, saved: Saved, listener: &std::net::TcpListener) -> Arc<Shared> {
    ownership::start();
    Shared::new(saved, Some(store), Upstreams::fake(&format!("http://{}", listener.local_addr().unwrap())), || {})
}

// The fixtures are what the real clients wrote when made-up people signed in
// to a stand-in server with no network: Codex 0.180.0, Claude Code 2.1.358
// and Antigravity 1.6.7. Change one only to what a client writes. An earlier
// Claude Code fixture had a field of our own making, so these tests passed
// while the pool refused every real sign-in. Each secret says “fictional”,
// which the leak checks look for.
const WORKSPACE: &str = "00000000-0000-4000-8000-0000000000c1";
const ANA_USER: &str = "00000000-0000-4000-8000-00000000000a";
const KIM_USER: &str = "00000000-0000-4000-8000-00000000000c";
const STUDIO: &str = "00000000-0000-4000-8000-0000000000b0";
const LAB: &str = "00000000-0000-4000-8000-0000000000b1";

fn token(claims: &Value) -> String {
    use base64::Engine as _;
    format!("fictional.{}.unsigned", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()))
}

fn codex() -> Value {
    codex_of("sam")
}

fn codex_of(name: &str) -> Value {
    let (issuer, client) = ("https://auth.openai.com", "app_EMoamEEZ73f0CkXaXp7hrann");
    let (user, email) = (format!("user-{name}"), format!("{name}@example.invalid"));
    let account = json!({"chatgpt_account_id":WORKSPACE, "chatgpt_user_id":user, "chatgpt_plan_type":"pro", "user_id":user});
    json!({
        "auth_mode":"chatgpt", "OPENAI_API_KEY":null,
        "tokens":{
            "id_token":token(&json!({
                "iss":issuer, "aud":[client], "iat":1798851181, "exp":1799715181, "sub":name, "email":email, "email_verified":true,
                "https://api.openai.com/auth":account
            })),
            "access_token":token(&json!({
                "iss":issuer, "aud":["https://api.openai.com/v1"], "iat":1798851181, "exp":1799715181, "client_id":client,
                "https://api.openai.com/auth":account
            })),
            "refresh_token":"fictional codex refresh",
            "oauth_provenance":{"issuer":issuer, "client_id":client},
            "login_owner_id":"fictional first sign-in", "account_id":WORKSPACE
        },
        "last_refresh":"2027-01-02T00:53:01.724326618Z"
    })
}

/// Claude Code's two files right after a sign-in in a clean folder.
fn claude() -> (Value, Value) {
    let auth = json!({"claudeAiOauth":{
        "accessToken":"fictional claude access", "refreshToken":"fictional claude refresh",
        "expiresAt":1798879812784_u64, "refreshTokenExpiresAt":1801443012784_u64,
        "scopes":["user:inference","user:profile","user:sessions:claude_code"],
        "subscriptionType":"max", "subscriptionTypeSource":"profile", "rateLimitTier":"default_claude_max_20x",
        "accountUuid":ANA_USER, "organizationUuid":STUDIO
    }});
    let profile = json!({
        "firstStartTime":"2027-01-02T00:50:12.170Z", "firstStartVersion":"2.1.358", "machineID":"fictional machine",
        "seenNotifications":{}, "hasResetAutoModeOptInForDefaultOffer":true, "migrationVersion":15, "userID":"fictional user",
        "autoDefaultNoticeOnAccount":true,
        "oauthAccount":{
            "accountUuid":ANA_USER, "emailAddress":"ana@example.invalid", "organizationUuid":STUDIO,
            "hasExtraUsageEnabled":false, "billingType":"stripe_subscription",
            "accountCreatedAt":"2025-01-01T00:00:00Z", "subscriptionCreatedAt":"2025-01-02T00:00:00Z",
            "ccOnboardingFlags":{}, "claudeCodeTrialEndsAt":null, "claudeCodeTrialDurationDays":null, "seatTier":null,
            "displayName":"Ana", "fullName":"Ana Example", "profileFetchedAt":1798851012850_u64,
            "organizationRole":"admin", "workspaceRole":null, "organizationName":"Studio"
        },
        "claudeCodeFirstTokenDate":null
    });
    (auth, profile)
}

/// The same sign-in in a folder in long use. Claude Code has listed the
/// accounts it met, each organization by name, and keeps the sign-ins of
/// MCP servers beside its own.
fn claude_in_use() -> (Value, Value) {
    let (mut auth, mut profile) = claude();
    auth["mcpOAuth"] = json!({"calendar|fictional":{"serverName":"calendar", "accessToken":"fictional calendar access"}});
    profile["knownAccounts"] = json!({
        ANA_USER:{"emailAddress":"ana@example.invalid", "organizations":{STUDIO:"Studio", LAB:"Lab"}},
        KIM_USER:{"emailAddress":"kim@example.invalid", "organizations":{LAB:"Lab"}}
    });
    profile["projects"] = json!({"/home/ana/work":{"hasTrustDialogAccepted":true}});
    (auth, profile)
}

fn agy() -> Value {
    json!({
        "token":{"access_token":"fictional agy access", "token_type":"Bearer", "refresh_token":"fictional agy refresh",
                 "expiry":"2027-01-02T01:58:03.894028261Z"},
        "auth_method":"consumer", "unified":true, "id_token_email":"kim@example.invalid", "tier_display_name":"g1-pro-tier"
    })
}

/// The file with a field that a later client could add among its tokens.
fn later(mut file: Value, tokens: &str) -> Value {
    file[tokens]["later_field"] = "retained".into();
    file
}

fn run(account: Target<'_>) -> Run {
    Run { provider: account.provider, generation: account.generation, id: account.id.into(), operation: "0123456789abcdef".into() }
}

fn replace(path: &Path, auth: &Value) {
    write_private(path, &serde_json::to_vec(auth).unwrap()).unwrap();
}

const SAM: Target = Target { provider: Provider::Codex, generation: 3, id: "0000000000000001" };
const ANA: Target = Target { provider: Provider::Claude, generation: 3, id: "0000000000000002" };
const KIM: Target = Target { provider: Provider::Antigravity, generation: 3, id: "0000000000000003" };

#[test]
#[ignore = "live: whole native sign-ins survive a private pool restart"]
fn a_native_sign_in_retains_only_the_matching_account_after_restart() {
    let name = "native_tests::a_native_sign_in_retains_only_the_matching_account_after_restart";
    let Ok(case) = std::env::var("POOL_TEST_CASE") else { return isolated(name, "default") };
    if case == "reopen" {
        assert_eq!(path(), std::env::temp_dir().join("config/olo/pool.vault"));
        let (store, saved) = Store::open().unwrap();
        assert!(saved.credentials.len() == 1 && saved.credentials["sam"].access == "fictional parked access");
        let pool = open(store, saved);
        let (auth, profile) = claude();
        let kept = json!({
            "oauthAccount":profile["oauthAccount"],
            "knownAccounts":{ANA_USER:{"emailAddress":"ana@example.invalid", "organizations":{STUDIO:"Studio"}}}
        });
        let ana = ANA.read(&pool).unwrap();
        assert!(ana.metadata == Some(kept) && ana.auth == later(auth, "claudeAiOauth"), "Claude lost the pair or kept unrelated settings");
        assert!(KIM.read(&pool).unwrap().auth == later(agy(), "token"), "agy lost native fields");
        assert!(SAM.read(&pool).unwrap().auth == later(codex(), "tokens"), "Codex lost native fields");
        for ask in [Ask::Status, Ask::View { running: false }] {
            let reply = answer(&pool, ask).to_string();
            for private in ["fictional", "example.invalid", "oauthAccount", WORKSPACE, KIM.id] {
                assert!(!reply.contains(private), "a sign-in escaped in a pool reply");
            }
        }
        return;
    }
    let pool = pool();
    let (auth, profile) = claude_in_use();
    assert_eq!(ANA.save(&pool, "save-ana", None, later(auth, "claudeAiOauth"), Some(profile)), Ok(1));
    assert_eq!(SAM.save(&pool, "save-sam", None, later(codex(), "tokens"), None), Ok(1));
    assert_eq!(KIM.save(&pool, "save-kim", None, later(agy(), "token"), None), Ok(1));
    drop(pool);

    let file = path().with_file_name(OWNERS);
    let bytes = std::fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"OAPN\x01") && !bytes.windows(9).any(|w| w == b"fictional"));
    // Simulate a crash with a partial temporary file before rename.
    write_private(&file.with_file_name(".pool.accounts.123.1.tmp"), &bytes[..bytes.len() / 2]).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", &format!("store::ownership_tests::{name}")])
        .env("POOL_TEST_CASE", "reopen").status().unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "live: mismatched native files and parked sign-ins in a private pool"]
fn a_mixed_or_shared_sign_in_never_enters_the_native_store() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::a_mixed_or_shared_sign_in_never_enters_the_native_store", "default");
    }
    let pool = pool();
    let before = ownership_bytes();
    for (field, wrong, why) in [
        ("/tokens/account_id", "another workspace", Failure::Mixed),
        ("/tokens/oauth_provenance/client_id", "other client", Failure::Mixed),
        ("/OPENAI_API_KEY", "fictional key", Failure::Invalid),
    ] {
        let mut file = codex();
        *file.pointer_mut(field).unwrap() = wrong.into();
        assert_eq!(SAM.save(&pool, "sam", None, file, None), Err(why), "{field}");
    }
    let mut file = codex();
    file["accounts"] = json!([{},{}]);
    assert_eq!(SAM.save(&pool, "sam", None, file, None), Err(Failure::Invalid));
    let mut file = codex();
    file["tokens"]["refresh_token"] = "fictional parked refresh".into();
    assert_eq!(SAM.save(&pool, "sam", None, file, None), Err(Failure::SharedRefresh));
    for (field, other) in [("accountUuid", KIM_USER), ("organizationUuid", LAB)] {
        let (auth, mut profile) = claude_in_use();
        profile["oauthAccount"][field] = other.into();
        assert_eq!(ANA.save(&pool, "ana", None, auth, Some(profile)), Err(Failure::Mixed), "{field}");
    }
    let mut file = agy();
    file["auth_method"] = "other".into();
    assert_eq!(KIM.save(&pool, "kim", None, file, None), Err(Failure::OtherKind));
    assert!(ownership_bytes() == before);

    KIM.save(&pool, "kim", None, agy(), None).unwrap();
    let standby = Target { id: "0000000000000004", ..KIM };
    assert_eq!(standby.save(&pool, "duplicate", None, agy(), None), Err(Failure::Duplicate));
    let mut other = agy();
    other["id_token_email"] = "ana@example.invalid".into();
    assert_eq!(standby.save(&pool, "other", None, other, None), Err(Failure::SharedRefresh));

    // The same person can have a separate sign-in for another organization.
    // Claude Code's list can still hold an address the person has changed.
    let (mut auth, mut profile) = claude_in_use();
    ANA.save(&pool, "ana", None, auth.clone(), Some(profile.clone())).unwrap();
    auth["claudeAiOauth"]["organizationUuid"] = LAB.into();
    auth["claudeAiOauth"]["refreshToken"] = "fictional lab refresh".into();
    profile["oauthAccount"]["organizationUuid"] = LAB.into();
    profile["knownAccounts"][ANA_USER]["emailAddress"] = "before@example.invalid".into();
    let original = ANA.read(&pool).unwrap();
    assert_eq!(ANA.save(&pool, "replace", Some(&original), auth.clone(), Some(profile.clone())), Err(Failure::Invalid));
    let lab = Target { id: "0000000000000005", ..ANA };
    let account = json!({"oauthAccount":profile["oauthAccount"]});
    assert_eq!(lab.save(&pool, "lab", None, auth, Some(profile)), Ok(1));
    assert!(lab.read(&pool).unwrap().metadata == Some(account), "an outdated address went with the sign-in");
    assert!(ownership_bytes()["programs"]["claude"]["native"]["active"] == ANA.id);
    assert!(ANA.read(&pool).unwrap() == original);
}

#[test]
#[ignore = "live: stale and repeated native saves against an isolated store"]
fn a_late_save_cannot_replay_an_older_native_sign_in() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::a_late_save_cannot_replay_an_older_native_sign_in", "default");
    }
    let pool = pool();
    SAM.save(&pool, "sam", None, codex(), None).unwrap();
    let original = SAM.read(&pool).unwrap();
    let mut next = codex();
    next["tokens"]["refresh_token"] = "fictional renewed".into();
    let save = || SAM.save(&pool, "renew", Some(&original), next.clone(), None);
    assert_eq!(save(), Ok(2));
    assert_eq!(save(), Ok(2));
    assert_eq!(SAM.save(&pool, "late", Some(&original), codex(), None), Err(Failure::Stale));
    let mut current = SAM.read(&pool).unwrap();
    let stale = Target { generation: 2, ..SAM };
    assert_eq!(stale.save(&pool, "wrong-generation", Some(&current), codex(), None), Err(Failure::Stale));
    current.auth = codex();
    assert_eq!(SAM.save(&pool, "wrong-prior", Some(&current), codex(), None), Err(Failure::Stale));
    let kept = SAM.read(&pool).unwrap();
    assert!(kept.auth == next && kept.revision == 2);
}
