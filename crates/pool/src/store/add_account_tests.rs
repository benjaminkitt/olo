//! Add Account, a run and an account change, each asked for over the private
//! socket as the daemon asks. A stand-in for each client signs in with the
//! home that the daemon gives the real one and leaves the real one's files.
use super::*;
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct Host {
    _daemon: UnixListener,
    addr: PathBuf,
    pool: Arc<Shared>,
}

impl Host {
    fn new(pool: Arc<Shared>) -> Self {
        let daemon = UnixListener::bind(std::env::var_os("OLO_ARMADA_SOCK").unwrap()).unwrap();
        let addr = std::env::temp_dir().join("pool.sock");
        crate::host::serve_at(pool.clone(), addr.clone()).unwrap();
        Self { _daemon: daemon, addr, pool }
    }

    fn send(&self, request: &Value) -> UnixStream {
        let mut socket = UnixStream::connect(&self.addr).unwrap();
        socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
        writeln!(socket, "{request}").unwrap();
        socket
    }

    /// What Armada shows of a program: each account's label, and the ID,
    /// sign-in and revision that runs, holds and saved quota refer to.
    fn accounts(&self, provider: Provider) -> Value {
        let socket = self.send(&json!({"do":"native_directory", "provider":provider, "revision":1}));
        let line = crate::host::read_said(&socket, HANG_GUARD).unwrap();
        assert!(!line.contains("fictional"), "a sign-in escaped in the account list");
        let mut list: Value = serde_json::from_str(&line).unwrap();
        assert!(list["managed"] == "ok", "the pool holds {}", provider.client());
        json!([list["active"].take(), list["accounts"].take()])
    }

    fn sign_in(&self, provider: Provider, operation: &str) -> SignIn {
        let socket = self.send(&json!({"do":"login", "provider":provider, "operation":operation}));
        SignIn { provider, socket, home: folder(provider).join(format!(".login-{operation}")) }
    }

    fn add(&self, account: Target<'_>, auth: &Value, profile: &Value) {
        let mut sign_in = self.sign_in(account.provider, account.id);
        assert_eq!(sign_in.say(b""), "O");
        sign_in.client(&auth.to_string(), &profile.to_string());
        assert_eq!(sign_in.say(b"C"), "A");
        sign_in.end(b"D");
    }

    /// The person signs in again to an account that is here, for the `time`. The pool's answer
    /// is `answer`. To `=?`, whether this replaces the active account's sign-in, they say yes.
    fn sign_in_again(&self, account: Target<'_>, time: &str, answer: &str) -> Value {
        let (mut auth, profile) = files(account.provider);
        let token = match account.provider {
            Provider::Claude => "/claudeAiOauth/refreshToken",
            Provider::Codex => "/tokens/refresh_token",
            Provider::Antigravity => "/token/refresh_token",
        };
        // (No two accounts can share one, whichever their programs.)
        *auth.pointer_mut(token).unwrap() = format!("fictional {time} {} refresh", account.provider.key()).into();
        // (The daemon gives every sign-in an ID of its own.)
        static NEXT: AtomicU64 = AtomicU64::new(0xf1);
        let mut sign_in = self.sign_in(account.provider, &format!("{:016x}", NEXT.fetch_add(1, Ordering::Relaxed)));
        assert_eq!(sign_in.say(b""), "O");
        sign_in.client(&auth.to_string(), &profile.to_string());
        assert_eq!(sign_in.say(b"C"), answer, "{}", account.provider.client());
        if answer == "=?" {
            assert_eq!(sign_in.say(b"Y"), "A");
            sign_in.end(b"D");
        } else {
            sign_in.end(b"");
        }
        auth
    }

    /// One request about a run, and the connection once the pool has answered `state`.
    fn ask(&self, what: &str, account: Target<'_>, state: &str) -> UnixStream {
        let socket = self.send(&json!({"do":what, "run":run(account)}));
        said(&socket, state);
        socket
    }

    /// Armada found no process of a run that can't be saved. The pool says what became of it.
    fn given_up(&self, account: Target<'_>) {
        let socket = self.send(&json!({"do":"abandon", "run":run(account)}));
        assert_eq!(crate::host::read_said(&socket, HANG_GUARD).unwrap(), r#"{"managed":"ok","unsaved":true}"#);
    }

    /// A whole change of account.
    fn change(&self, operation: &str, from: (Target<'_>, u64), to: (Target<'_>, u64)) {
        let mut socket = self.send(&switch(operation, from, to));
        said(&socket, "staged");
        socket.write_all(b"P").unwrap();
        said(&socket, "ok");
    }

    /// The home of a run or a quota check, ready for its client.
    fn start(&self, what: &str, account: Target<'_>) -> (UnixStream, PathBuf) {
        let socket = self.ask(what, account, "ok");
        let check = if what == "check" { ".check-" } else { "" };
        (socket, folder(account.provider).join(format!("{check}{}-{}", account.generation, account.id)))
    }
}

/// Asks for a change of account. `from` and `to` were each signed in at the revision beside them.
fn switch(operation: &str, from: (Target<'_>, u64), to: (Target<'_>, u64)) -> Value {
    let version = |(account, revision): (Target<'_>, u64)| json!({"id":account.id, "sign_in":revision, "revision":revision});
    let change = json!({"provider":from.0.provider, "operation":operation, "generation":from.0.generation, "from":version(from), "to":version(to)});
    json!({"do":"native_switch", "change":change})
}

/// Where the pool keeps the homes of one program.
fn folder(provider: Provider) -> PathBuf {
    olo_xdg::config_dir().join("managed").join(provider.key())
}

fn said(socket: &UnixStream, state: &str) {
    assert_eq!(crate::host::read_said(socket, HANG_GUARD).unwrap(), format!(r#"{{"managed":"{state}"}}"#));
}

/// The daemon asks for the last save once the client has exited.
fn finish(mut socket: UnixStream) {
    socket.write_all(b"F").unwrap();
    said(&socket, "ok");
}

/// The daemon goes without a last save, and the pool has let go of the folder.
fn cut_short(mut socket: UnixStream) {
    socket.shutdown(Shutdown::Write).unwrap();
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
}

fn found(path: PathBuf) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// The copy of a file that a run left and the pool could not save.
fn unsaved(home: &Path, file: &str) -> Option<Value> {
    let path = home.join(format!("{file}.unsaved"));
    let mode = fs::metadata(&path).ok()?.permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "others can read what the run left");
    Some(found(path))
}

/// One Add Account, in the daemon's words.
struct SignIn {
    provider: Provider,
    socket: UnixStream,
    home: PathBuf,
}

impl SignIn {
    /// The pool's answer to `command`. A refusal is `N`, its reason and the
    /// end of the connection. `=?` asks about the active account.
    fn say(&mut self, command: &[u8]) -> String {
        self.socket.write_all(command).unwrap();
        let mut said = vec![0];
        self.socket.read_exact(&mut said).unwrap();
        if said == b"N" {
            self.socket.read_to_end(&mut said).unwrap();
        } else if said == b"=" {
            said.push(0);
            self.socket.read_exact(&mut said[1..]).unwrap();
        }
        String::from_utf8(said).unwrap()
    }

    /// The pool closes its side once it has cleaned up.
    fn end(mut self, command: &[u8]) {
        self.socket.write_all(command).unwrap();
        self.socket.shutdown(Shutdown::Write).unwrap();
        assert_eq!(self.socket.read(&mut [0]).unwrap(), 0);
        assert!(!self.home.exists(), "{} left its sign-in behind", self.provider.client());
    }

    /// The client signs in: `auth` and `profile` are its files. It knows
    /// where they belong only from the environment.
    fn client(&self, auth: &str, profile: &str) {
        let script = match self.provider {
            Provider::Claude => {
                r#"mkdir "$CLAUDE_CONFIG_DIR/backups"
                printf %s "$AUTH" > "$CLAUDE_CONFIG_DIR/.credentials.json"
                printf %s "$PROFILE" > "$CLAUDE_CONFIG_DIR/.claude.json""#
            }
            Provider::Codex => {
                r#"mkdir "$CODEX_HOME/log" "$CODEX_HOME/tmp"
                : > "$CODEX_HOME/auth.json.lock"
                printf %s "$AUTH" > "$CODEX_HOME/auth.json""#
            }
            Provider::Antigravity => {
                r#"mkdir "$HOME/.gemini/antigravity-cli/cache"
                printf %s "$AUTH" > "$HOME/.gemini/antigravity-cli/antigravity-oauth-token-unified"
                : > "$HOME/.gemini/antigravity-unified-session""#
            }
        };
        let mut client = Command::new("/bin/sh");
        client.args(["-c", &format!("set -eu; umask 077\n{script}")]).env_clear().env("PATH", "/usr/bin:/bin");
        client.env("HOME", &self.home).env("AUTH", auth).env("PROFILE", profile);
        match self.provider {
            Provider::Claude => client.env("CLAUDE_CONFIG_DIR", self.home.join(".claude")),
            Provider::Codex => client.env("CODEX_HOME", self.home.join(".codex")),
            Provider::Antigravity => &mut client,
        };
        assert!(client.status().unwrap().success());
    }

    fn signs_in(&self) {
        let (auth, profile) = files(self.provider);
        self.client(&auth.to_string(), &profile.to_string());
    }
}

/// What today's client writes for its made-up person. Only Claude Code has
/// a profile.
fn files(provider: Provider) -> (Value, Value) {
    match provider {
        Provider::Claude => claude(),
        Provider::Codex => (codex(), Value::Null),
        Provider::Antigravity => (agy(), Value::Null),
    }
}

/// Ana's sign-in to the lab's organization, which is an account of its own.
fn lab_files() -> (Value, Value) {
    let (mut auth, mut profile) = claude();
    auth["claudeAiOauth"]["organizationUuid"] = LAB.into();
    auth["claudeAiOauth"]["refreshToken"] = "fictional lab refresh".into();
    profile["oauthAccount"]["organizationUuid"] = LAB.into();
    (auth, profile)
}

/// Every file here with a secret or an address in plain text.
fn readable(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                let bytes = fs::read(entry.path()).unwrap();
                if [&b"fictional"[..], b"example.invalid"].iter().any(|word| bytes.windows(word.len()).any(|w| w == *word)) {
                    found.push(entry.path());
                }
            }
        }
    }
    found.sort();
    found
}

#[test]
#[ignore = "live: each client's own files through Add Account on a private pool"]
fn a_sign_in_that_its_client_reports_as_done_is_saved() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_sign_in_that_its_client_reports_as_done_is_saved", "socket");
    }
    // The person's everyday sign-ins, where each client keeps them.
    let root = std::env::temp_dir();
    let token = ".gemini/antigravity-cli/antigravity-oauth-token-unified";
    let everyday = [token, "claude/.claude.json", "claude/.credentials.json", "codex/auth.json"].map(|file| root.join(file));
    for file in &everyday {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, format!("fictional everyday sign-in in {}", file.display())).unwrap();
    }
    let contents = || everyday.each_ref().map(|file| fs::read(file).unwrap());
    let before = contents();

    let host = Host::new(pool());
    for (account, label) in [(ANA, "ana@example.invalid"), (SAM, "sam@example.invalid"), (KIM, "kim@example.invalid")] {
        let provider = account.provider;
        // The person cancels after signing in, and then closes the window.
        for command in [&b"X"[..], b""] {
            let mut stopped = host.sign_in(provider, "00000000000000f0");
            assert_eq!(stopped.say(b""), "O");
            stopped.signs_in();
            stopped.end(command);
            assert_eq!(readable(&root), everyday, "{} after a canceled sign-in", provider.client());
            assert!(host.accounts(provider) == json!([null, []]));
        }
        let mut sign_in = host.sign_in(provider, account.id);
        assert_eq!(sign_in.say(b""), "O");
        sign_in.signs_in();
        assert_eq!(sign_in.say(b"C"), "A", "{} signed in and was not saved", provider.client());
        sign_in.end(b"D");
        assert!(host.accounts(provider) == json!([account.id, [row(account, 1, 1, label)]]));
        let saved = account.active(&host.pool).unwrap();
        let (auth, profile) = files(provider);
        let kept = (provider == Provider::Claude).then(|| json!({"oauthAccount":profile["oauthAccount"]}));
        assert!(saved.auth == auth && saved.metadata == kept, "{} was saved with other files", provider.client());
        assert_eq!(readable(&root), everyday, "{} after a saved sign-in", provider.client());
    }
    assert!(contents() == before, "Add Account changed an everyday sign-in");
}

#[test]
#[ignore = "live: every sign-in that Add Account refuses on a private pool"]
fn a_refused_sign_in_gives_its_reason_and_leaves_nothing() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_refused_sign_in_gives_its_reason_and_leaves_nothing", "socket");
    }
    let root = std::env::temp_dir();
    let host = Host::new(pool());
    let operation = "00000000000000f0";
    let refused = |what: &str, provider, files: Option<(String, String)>, reason: &str| {
        let mut sign_in = host.sign_in(provider, operation);
        assert_eq!(sign_in.say(b""), "O", "{what}");
        if let Some((auth, profile)) = files {
            sign_in.client(&auth, &profile);
        }
        assert_eq!(sign_in.say(b"C"), reason, "{what}");
        assert!(!sign_in.home.exists() && readable(&root).is_empty(), "{what} left a sign-in behind");
        assert!(host.accounts(provider) == json!([null, []]), "{what}");
    };
    let text = |(auth, profile): (Value, Value)| Some((auth.to_string(), profile.to_string()));
    for provider in Provider::ALL {
        refused("a client that wrote nothing", provider, None, "Nm");
    }
    // Claude Code says “Login successful.” for these two as well. In the
    // first, the provider did not say whose sign-in it is.
    let (mut auth, mut profile) = claude();
    let oauth = auth["claudeAiOauth"].as_object_mut().unwrap();
    oauth.retain(|key, _| !key.ends_with("Uuid") && key != "subscriptionTypeSource");
    oauth["subscriptionType"] = Value::Null;
    oauth["rateLimitTier"] = Value::Null;
    profile.as_object_mut().unwrap().remove("oauthAccount");
    refused("a sign-in that names nobody", Provider::Claude, text((auth, profile)), "Nn");
    let (_, mut profile) = claude();
    profile["primaryApiKey"] = "fictional key".into();
    profile["customApiKeyResponses"] = json!({"approved":["fictional key"], "rejected":[]});
    profile["savedApiKeyAccount"] = json!({"keyEnd":"fictional key", "accountUuid":ANA_USER, "organizationUuid":STUDIO});
    refused("a Console account", Provider::Claude, text((json!({}), profile)), "Nk");
    let key = json!({"auth_mode":"apikey", "OPENAI_API_KEY":"fictional key"});
    refused("an API key in Codex", Provider::Codex, text((key, Value::Null)), "Nk");
    let mut other = agy();
    other["auth_method"] = "other".into();
    refused("an Antigravity account that is not personal", Provider::Antigravity, text((other, Value::Null)), "Nk");
    let (auth, mut profile) = claude();
    profile["oauthAccount"]["organizationUuid"] = LAB.into();
    refused("two organizations", Provider::Claude, text((auth, profile)), "Nx");
    let whole = codex().to_string();
    refused("half a file", Provider::Codex, Some((whole[..whole.len() / 2].into(), String::new())), "Nu");
    let mut parked = codex();
    parked["tokens"]["refresh_token"] = "fictional parked refresh".into();
    refused("a sign-in that Token Manager uses", Provider::Codex, text((parked, Value::Null)), "Nt");

    // These stop a sign-in before it starts.
    let mut open = host.sign_in(Provider::Claude, operation);
    assert_eq!(open.say(b""), "O");
    assert_eq!(host.sign_in(Provider::Claude, "00000000000000f1").say(b""), "Nb", "a second sign-in");
    open.end(b"X");
    fs::set_permissions(folder(Provider::Codex), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(host.sign_in(Provider::Codex, operation).say(b""), "Nf", "a folder that others can read");

    // A refusal does not stop the next sign-in.
    let (auth, profile) = claude();
    host.add(ANA, &auth, &profile);
}

const SECOND: Target = Target { id: "000000000000000a", ..SAM };
const LAST: Target = Target { id: "0000000000000004", ..SAM };
const OTHER: Target = Target { id: "0000000000000007", ..SAM };

/// The tokens of another sign-in to the same Codex account. Codex makes a
/// new `login_owner_id` each time.
fn codex_again(sign_in: &str) -> Value {
    let mut file = codex();
    file["tokens"]["login_owner_id"] = format!("fictional {sign_in} sign-in").into();
    file["tokens"]["refresh_token"] = format!("fictional {sign_in} refresh").into();
    file
}

/// A Codex account as v2027.01.01 saved it.
fn saved_codex(auth: &Value, sign_in: u64, revision: u64) -> Value {
    json!({"revision":revision, "sign_in":sign_in, "operation":format!("save-{sign_in}-{revision}"), "auth":auth})
}

fn row(account: Target<'_>, sign_in: u64, revision: u64, label: &str) -> Value {
    json!({"id":account.id, "sign_in":sign_in, "revision":revision, "label":label, "disabled":false})
}

/// Puts accounts in `doc` as an earlier build left them there.
fn earlier(mut doc: Value, accounts: &[(Provider, Value)]) {
    for (provider, native) in accounts {
        doc["programs"][provider.key()]["native"] = native.clone();
    }
    Store::open().unwrap().0.write_ownership(&serde_json::to_vec(&doc).unwrap()).unwrap();
}

#[test]
#[ignore = "live: a private pool as earlier releases saved it"]
fn accounts_from_an_earlier_release_keep_their_ids_and_still_renew() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::accounts_from_an_earlier_release_keep_their_ids_and_still_renew", "socket");
    }
    let store = fixture("default");
    crate::clients::require_accounts(true).unwrap();
    // v2026.12.14 wrote no order and no `sign_in`, and kept an organization
    // in Claude Code's list as an object. Its Antigravity used the older file.
    let (ana, profile) = claude();
    let account = json!({
        "oauthAccount":profile["oauthAccount"],
        "knownAccounts":{ANA_USER:{"emailAddress":"ana@example.invalid", "organizations":{STUDIO:{"organizationName":"Studio"}}}}
    });
    let mut kim = agy();
    kim.as_object_mut().unwrap().retain(|key, _| key != "unified" && key != "tier_display_name");
    let claude = json!({"active":ANA.id, "records":{ANA.id:{"revision":4, "operation":"save-ana", "auth":ana, "metadata":account}}});
    let agy = json!({"active":KIM.id, "records":{KIM.id:{"revision":2, "operation":"save-kim", "auth":kim}}});
    // v2027.01.01 could save one Codex account twice.
    let (second, last) = (codex_again("second"), codex_again("last"));
    let records = json!({SECOND.id:saved_codex(&second, 5, 7), LAST.id:saved_codex(&last, 2, 2)});
    let codex = json!({"active":LAST.id, "order":[SECOND.id, LAST.id], "records":records});
    let program = json!({"mode":"account_pool", "generation":3, "parked":[]});
    let doc = json!({"programs":{"agy":program, "claude":program, "codex":program}});
    earlier(doc, &[(Provider::Claude, claude), (Provider::Antigravity, agy), (Provider::Codex, codex)]);
    let host = Host::new(open(store, Saved::default()));
    assert!(host.accounts(Provider::Claude) == json!([ANA.id, [row(ANA, 4, 4, "ana@example.invalid")]]));
    assert!(host.accounts(Provider::Antigravity) == json!([KIM.id, [row(KIM, 2, 2, "kim@example.invalid")]]));
    assert!(host.accounts(Provider::Codex) == json!([LAST.id, [row(SECOND, 5, 7, "sam@example.invalid"), row(LAST, 2, 2, "sam@example.invalid")]]));
    assert!(ANA.read(&host.pool).unwrap().metadata == Some(account));

    // The next run of each active account renews it in place. A quota check
    // renews the copy on standby.
    let renewed = |auth: &Value, tokens: &str, key: &str| {
        let mut next = auth.clone();
        next[tokens][key] = format!("{} renewed", auth[tokens][key].as_str().unwrap()).into();
        next
    };
    for (what, account, file, next) in [
        ("manage", ANA, ".credentials.json", renewed(&ana, "claudeAiOauth", "refreshToken")),
        ("manage", KIM, ".gemini/antigravity-cli/antigravity-oauth-token", renewed(&kim, "token", "refresh_token")),
        ("manage", LAST, "auth.json", renewed(&last, "tokens", "refresh_token")),
        ("check", SECOND, "auth.json", renewed(&second, "tokens", "refresh_token")),
    ] {
        let (socket, home) = host.start(what, account);
        replace(&home.join(file), &next);
        finish(socket);
        assert!(account.read(&host.pool).unwrap().auth == next, "{what} did not renew {}", account.provider.client());
    }
    assert!(host.accounts(Provider::Claude) == json!([ANA.id, [row(ANA, 4, 5, "ana@example.invalid")]]));
    assert!(host.accounts(Provider::Antigravity) == json!([KIM.id, [row(KIM, 2, 3, "kim@example.invalid")]]));
    assert!(host.accounts(Provider::Codex) == json!([LAST.id, [row(SECOND, 5, 8, "sam@example.invalid"), row(LAST, 2, 3, "sam@example.invalid")]]));
}

#[test]
#[ignore = "live: one Codex account signed in again on a private pool"]
fn signing_in_to_codex_again_adds_no_second_copy() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::signing_in_to_codex_again_adds_no_second_copy", "socket");
    }
    let host = Host::new(pool());
    let sign_in = |operation: &str, auth: &Value| {
        let mut sign_in = host.sign_in(Provider::Codex, operation);
        assert_eq!(sign_in.say(b""), "O");
        sign_in.client(&auth.to_string(), "");
        sign_in
    };
    host.add(SAM, &codex(), &Value::Null);
    let mut again = sign_in("00000000000000f0", &codex_again("second"));
    assert_eq!(again.say(b"C"), "=?");
    again.end(b"");
    assert!(host.accounts(Provider::Codex) == json!([SAM.id, [row(SAM, 1, 1, "sam@example.invalid")]]));
    assert!(SAM.active(&host.pool).unwrap().auth == codex());

    // A pool that already has the account twice keeps both copies. The
    // active one answers for it.
    let last = codex_again("last");
    let mut kim = codex_of("kim");
    kim["tokens"]["refresh_token"] = "fictional kim refresh".into();
    let records = json!({SECOND.id:saved_codex(&codex_again("second"), 5, 7), LAST.id:saved_codex(&last, 2, 2), OTHER.id:saved_codex(&kim, 1, 1)});
    let pool = |active: &str, order: [&str; 3]| earlier(ownership_bytes(), &[(Provider::Codex, json!({"active":active, "order":order, "records":records}))]);
    let (sam, kim) = ("sam@example.invalid", "kim@example.invalid");
    pool(LAST.id, [SECOND.id, LAST.id, OTHER.id]);
    let mut again = sign_in("00000000000000f1", &codex_again("third"));
    assert_eq!(again.say(b"C"), "=?");
    again.end(b"");
    assert!(host.accounts(Provider::Codex) == json!([LAST.id, [row(SECOND, 5, 7, sam), row(LAST, 2, 2, sam), row(OTHER, 1, 1, kim)]]));
    // With both on standby, the person is asked about the one listed first.
    pool(OTHER.id, [SECOND.id, OTHER.id, LAST.id]);
    let mut again = sign_in("00000000000000f2", &codex_again("third"));
    assert_eq!(again.say(b"C"), "?");
    assert_eq!(again.say(b"Y"), "A");
    again.end(b"D");
    assert!(host.accounts(Provider::Codex) == json!([OTHER.id, [row(SECOND, 8, 8, sam), row(OTHER, 1, 1, kim), row(LAST, 2, 2, sam)]]));
    assert!(SECOND.read(&host.pool).unwrap().auth == codex_again("third"));
    assert!(LAST.read(&host.pool).unwrap().auth == last);
}

/// A provider can end an account's sign-in, and the person can log out in the program. They
/// sign in to that account again without a second copy, and its next run has the new sign-in
/// beside everything it had.
#[test]
#[ignore = "live: each program's active account signed in again on a private pool"]
fn an_active_account_can_be_signed_in_again() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::an_active_account_can_be_signed_in_again", "socket");
    }
    // An earlier release saved Kim's account, from the file that agy used then.
    let store = fixture("default");
    crate::clients::require_accounts(true).unwrap();
    let mut kim = agy();
    kim.as_object_mut().unwrap().retain(|key, _| key != "unified" && key != "tier_display_name");
    let kim = json!({"active":KIM.id, "order":[KIM.id], "records":{KIM.id:{"revision":1, "sign_in":1, "operation":"save-kim", "auth":kim}}});
    let program = json!({"mode":"account_pool", "generation":3, "parked":[]});
    earlier(json!({"programs":{"agy":program, "claude":program, "codex":program}}), &[(Provider::Antigravity, kim)]);
    let host = Host::new(open(store, Saved::default()));
    // Claude Code keeps an MCP server's sign-in and the folders that Ana trusts in its two files.
    let (mut in_use, mut used) = claude_in_use();
    used.as_object_mut().unwrap().remove("knownAccounts");
    for (account, label) in [(ANA, "ana@example.invalid"), (SAM, "sam@example.invalid"), (KIM, "kim@example.invalid")] {
        let provider = account.provider;
        if provider != Provider::Antigravity {
            let (auth, profile) = files(provider);
            host.add(account, &auth, &profile);
        }
        // Claude Code 2.1.358 empties both tokens once its provider has refused them. A
        // log-out in Codex 0.180.0 removes the file. Antigravity 1.6.7 keeps what was refused.
        let signed_out = |home: &Path| match provider {
            Provider::Claude => {
                let mut left = in_use.clone();
                left["claudeAiOauth"]["accessToken"] = "".into();
                left["claudeAiOauth"]["refreshToken"] = "".into();
                replace(&home.join(".credentials.json"), &left);
            }
            Provider::Codex => fs::remove_file(home.join("auth.json")).unwrap(),
            Provider::Antigravity => {}
        };
        let (socket, home) = host.start("manage", account);
        fs::write(home.join("conversation"), "kept").unwrap();
        if provider == Provider::Claude {
            replace(&home.join(".claude.json"), &used);
        }
        host.sign_in_again(account, "early", "B");
        signed_out(&home);
        finish(socket);
        // A quota check is refused too, and stops neither the person nor the next run.
        let (socket, check) = host.start("check", account);
        signed_out(&check);
        finish(socket);
        let auth = host.sign_in_again(account, "second", "=?");
        assert!(host.accounts(provider) == json!([account.id, [row(account, 2, 2, label)]]), "{} has other accounts now", provider.client());
        let (socket, next) = host.start("manage", account);
        assert!(next == home && fs::read(home.join("conversation")).unwrap() == b"kept");
        let found = |file: &str| found(home.join(file));
        match provider {
            Provider::Claude => {
                in_use["claudeAiOauth"] = auth["claudeAiOauth"].clone();
                assert!(found(".credentials.json") == in_use && found(".claude.json") == used, "the next run lost what Claude Code keeps");
            }
            Provider::Codex => assert!(found("auth.json") == auth),
            Provider::Antigravity => {
                let folder = home.join(".gemini");
                assert!(found(".gemini/antigravity-cli/antigravity-oauth-token-unified") == auth);
                assert!(folder.join("antigravity-unified-session").exists() && !folder.join("antigravity-cli/antigravity-oauth-token").exists());
            }
        }
        finish(socket);
    }
    // No run has used this sign-in yet when its account changes.
    let mut other = codex_of("kim");
    other["tokens"]["refresh_token"] = "fictional kim refresh".into();
    host.add(OTHER, &other, &Value::Null);
    host.sign_in_again(SAM, "third", "=?");
    host.change("000000000000000a", (SAM, 3), (OTHER, 1));
}

/// The pool never saves an older sign-in over a newer one, or another account's. Such a run
/// used to lock its program's accounts for good: nobody could sign in or change anything. What
/// it left stays beside the account's sign-in until that has been used.
#[test]
#[ignore = "live: runs that a private pool refuses to save, each followed by a sign-in"]
fn after_a_run_that_cannot_be_saved_the_person_can_sign_in_again() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::after_a_run_that_cannot_be_saved_the_person_can_sign_in_again", "socket");
    }
    let host = Host::new(pool());
    // Codex is still writing a renewal at the last save. Once it has ended, that is a sign-in
    // like any other, so there is nothing to give up.
    host.add(SAM, &codex(), &Value::Null);
    let (mut socket, home) = host.start("manage", SAM);
    let backup = ["auth.json", ".revision"].map(|file| (home.join(file), fs::read(home.join(file)).unwrap()));
    let mut renewed = codex();
    renewed["tokens"]["refresh_token"] = "fictional renewal".into();
    fs::write(home.join("auth.json"), r#"{"auth_mode":"chat"#).unwrap();
    socket.write_all(b"F").unwrap();
    said(&socket, "incomplete");
    cut_short(socket);
    replace(&home.join("auth.json"), &renewed);
    host.ask("abandon", SAM, "ok");
    assert!(SAM.read(&host.pool).unwrap().auth == renewed && unsaved(&home, "auth.json").is_none(), "a renewal was given up");
    // Sam puts a backup of the folder back, from before that renewal.
    for (file, bytes) in &backup {
        write_private(file, bytes).unwrap();
    }
    host.ask("manage", SAM, "conflict");
    assert!(backup.iter().all(|(file, bytes)| fs::read(file).unwrap() == *bytes) && SAM.read(&host.pool).unwrap().auth == renewed, "the refused start changed a sign-in");
    assert!(unsaved(&home, "auth.json") == Some(codex()));
    host.sign_in_again(SAM, "second", "=?");
    let mut other = codex_of("kim");
    other["tokens"]["refresh_token"] = "fictional kim refresh".into();
    host.add(OTHER, &other, &Value::Null);
    host.change("000000000000000a", (SAM, 3), (OTHER, 1));
    assert!(unsaved(&home, "auth.json").is_none() && !home.join("auth.json").exists(), "a sign-in is left where no run will use it");

    // Ana chose her lab's account inside Claude Code. That is another account, so the last
    // save is refused.
    let (auth, profile) = claude();
    host.add(ANA, &auth, &profile);
    let (mut socket, home) = host.start("manage", ANA);
    let (lab_auth, lab_profile) = lab_files();
    replace(&home.join(".credentials.json"), &lab_auth);
    replace(&home.join(".claude.json"), &lab_profile);
    socket.write_all(b"F").unwrap();
    said(&socket, "incomplete");
    host.ask("abandon", ANA, "busy");
    cut_short(socket);
    let lab = Target { id: "0000000000000005", ..ANA };
    host.ask("abandon", lab, "conflict");
    host.given_up(ANA);
    host.ask("abandon", ANA, "ok");
    assert!(found(home.join(".credentials.json")) == lab_auth && ANA.read(&host.pool).unwrap().auth == auth, "giving the run up changed a sign-in");
    host.ask("manage", ANA, "incomplete");
    let auth = host.sign_in_again(ANA, "second", "=?");
    let (socket, _) = host.start("manage", ANA);
    assert!(found(home.join(".credentials.json")) == auth && found(home.join(".claude.json"))["oauthAccount"] == profile["oauthAccount"]);
    let left = || [".credentials.json", ".claude.json"].map(|file| unsaved(&home, file));
    assert!(left() == [Some(lab_auth.clone()), Some(lab_profile.clone())], "the sign-in that the run left is gone");
    finish(socket);
    assert!(left() == [None, None]);

    // The folder itself can be gone, here after a change of account.
    host.add(lab, &lab_auth, &lab_profile);
    host.change("000000000000000b", (ANA, 2), (lab, 1));
    let lab = Target { generation: 4, ..lab };
    let (socket, home) = host.start("manage", lab);
    cut_short(socket);
    fs::remove_dir_all(&home).unwrap();
    host.ask("manage", lab, "incomplete");
    host.given_up(lab);
    let (socket, _) = host.start("manage", lab);
    assert!(found(home.join(".credentials.json")) == lab_auth);
    finish(socket);
    host.change("000000000000000c", (lab, 1), (ANA, 2));
}

/// Codex writes its sign-in over the old one, so a power cut can leave the file empty. The
/// vault has had that sign-in since the moment it was written.
#[test]
#[ignore = "live: runs on a private pool that a power cut ended"]
fn a_sign_in_lost_in_a_power_cut_comes_back_from_the_vault() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_sign_in_lost_in_a_power_cut_comes_back_from_the_vault", "socket");
    }
    let host = Host::new(pool());
    for account in [ANA, SAM, KIM] {
        let (auth, profile) = files(account.provider);
        host.add(account, &auth, &profile);
        let (mut socket, home) = host.start("manage", account);
        let file = home.join(match account.provider {
            Provider::Claude => ".credentials.json",
            Provider::Codex => "auth.json",
            Provider::Antigravity => ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        });
        let whole = fs::read(&file).unwrap();
        for left in [vec![], vec![0u8; whole.len()]] {
            cut_short(socket);
            fs::write(&file, left).unwrap();
            finish(host.ask("manage", account, "ok"));
            socket = host.ask("manage", account, "ok");
            assert!(fs::read(&file).unwrap() == whole, "{} starts without its sign-in", account.provider.client());
        }
        finish(socket);
    }
    // Without Claude Code's profile nothing says whose sign-in is there. So Ana signs in again,
    // and both files are as in a new folder.
    let (socket, home) = host.start("manage", ANA);
    cut_short(socket);
    fs::write(home.join(".credentials.json"), "{\"claudeAi").unwrap();
    fs::write(home.join(".claude.json"), "").unwrap();
    host.ask("manage", ANA, "incomplete");
    host.given_up(ANA);
    host.ask("manage", ANA, "incomplete");
    let auth = host.sign_in_again(ANA, "second", "=?");
    let (socket, _) = host.start("manage", ANA);
    let profile = json!({"oauthAccount":claude().1["oauthAccount"], "hasCompletedOnboarding":true, "theme":"auto"});
    assert!(found(home.join(".credentials.json")) == auth && found(home.join(".claude.json")) == profile);
    finish(socket);
}

#[test]
#[ignore = "live: Claude Code's folder for a first run and for an account change"]
fn a_new_claude_folder_skips_first_run_setup_and_trusts_nothing() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_new_claude_folder_skips_first_run_setup_and_trusts_nothing", "socket");
    }
    // What Claude Code 2.1.358 added to its profile and its settings when a
    // person kept the theme it offered and read the security notes.
    let finished = json!({"hasCompletedOnboarding":true, "lastOnboardingVersion":"2.1.358"});
    let settings = json!({"theme":"auto"});
    let (done, theme) = (&finished["hasCompletedOnboarding"], &settings["theme"]);
    let ready = |profile: &Value| json!({"oauthAccount":profile["oauthAccount"], "hasCompletedOnboarding":done, "theme":theme});
    let found = |home: &Path| found(home.join(".claude.json"));
    let host = Host::new(pool());
    let (auth, profile) = claude();
    host.add(ANA, &auth, &profile);
    let lab = Target { id: "0000000000000005", ..ANA };
    let (auth, lab_profile) = lab_files();
    host.add(lab, &auth, &lab_profile);

    let (socket, old) = host.start("manage", ANA);
    assert!(found(&old) == ready(&profile), "a first run would stop at Claude Code's setup, or trust a folder");
    // What the person sets there is theirs, in the next run too.
    let mut used = ready(&profile);
    used["theme"] = "dark".into();
    used["projects"] = json!({"/home/ana/work":{"hasTrustDialogAccepted":true}});
    replace(&old.join(".claude.json"), &used);
    finish(socket);
    finish(host.start("manage", ANA).0);
    assert!(found(&old) == used, "a later run lost the person's settings");

    let change = || {
        let socket = host.send(&switch("000000000000000a", (ANA, 1), (lab, 1)));
        said(&socket, "staged");
        socket
    };
    let publish = |mut socket: UnixStream, state: &str| {
        socket.write_all(b"P").unwrap();
        said(&socket, state);
    };
    let next = Target { generation: 4, ..lab };
    let new = old.with_file_name(format!("4-{}", lab.id));
    let socket = change();
    assert!(found(&new) == ready(&lab_profile), "the next account would stop at Claude Code's setup, or trust a folder");
    let mut trusting = ready(&lab_profile);
    trusting["projects"] = used["projects"].clone();
    replace(&new.join(".claude.json"), &trusting);
    publish(socket, "conflict");
    // An earlier build staged the account alone. An update in the middle of
    // that change finishes it.
    replace(&new.join(".claude.json"), &json!({"oauthAccount":lab_profile["oauthAccount"]}));
    let socket = change();
    assert!(found(&new) == ready(&lab_profile));
    publish(socket, "ok");
    assert!(!old.join(".credentials.json").exists() && found(&old) == used);
    let (socket, home) = host.start("manage", next);
    assert!(home == new);
    finish(socket);
}

/// Claude Code keeps a person's sign-ins to MCP servers in the file with the account's own. They
/// used to stop every change of account. They stay in the folder that the account leaves, and
/// the next account's folder gets none of them.
#[test]
#[ignore = "live: Claude Code's accounts changed on a private pool after an MCP server's sign-in"]
fn a_change_of_account_leaves_mcp_sign_ins_where_they_are() {
    use crate::ownership::managed::Installation;
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_change_of_account_leaves_mcp_sign_ins_where_they_are", "socket");
    }
    let host = Host::new(pool());
    let (auth, profile) = claude();
    host.add(ANA, &auth, &profile);
    let (lab_auth, lab_profile) = lab_files();
    let lab = Target { id: "0000000000000005", ..ANA };
    host.add(lab, &lab_auth, &lab_profile);
    let servers = &claude_in_use().0["mcpOAuth"];
    // Each account's first run starts with its own sign-in alone. The person signs in to a server.
    let first_run = |account: Target<'_>, auth: &Value| {
        let (socket, home) = host.start("manage", account);
        let file = home.join(".credentials.json");
        assert!(found(file.clone()) == *auth, "a new folder has more than its account's sign-in");
        let mut both = auth.clone();
        both["mcpOAuth"] = servers.clone();
        replace(&file, &both);
        finish(socket);
        file
    };
    let left = |file: &Path| {
        assert!(found(file.into()) == json!({"mcpOAuth":servers}), "the folder lost a server's sign-in, or kept the account's");
        assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
    };
    let anas = first_run(ANA, &auth);
    host.change("000000000000000a", (ANA, 1), (lab, 1));
    left(&anas);

    // On the way back the pool stops after it took the account's sign-in out of the file and
    // before it recorded that. The daemon then asks for the same change again.
    let lab = Target { generation: 4, ..lab };
    let labs = first_run(lab, &lab_auth);
    let back = switch("000000000000000b", (lab, 1), (ANA, 1));
    let change = Installation::open(serde_json::from_value(back["change"].clone()).unwrap()).unwrap();
    assert!(change.prepare(&host.pool).unwrap());
    change.publish(&host.pool).unwrap();
    change.verify(&host.pool).unwrap();
    crate::store::tests::WRITE_ERRORS.with(|errors| errors.borrow_mut().push(std::io::ErrorKind::PermissionDenied));
    assert_eq!(change.retire(&host.pool), Err(Failure::Store));
    drop(change);
    left(&labs);
    said(&host.send(&back), "ok");
    first_run(Target { generation: 5, ..ANA }, &auth);
    left(&labs);
    left(&anas);
}

/// A sign-in that nobody finished used to hold up every change of its program for good. A
/// question without an answer goes with its window. A save that failed waits for the person's
/// next try, until a change comes first.
#[test]
#[ignore = "live: a quota check and both changes on a private pool after unfinished sign-ins"]
fn a_sign_in_that_nobody_finished_holds_up_no_change() {
    if std::env::var_os("POOL_TEST_CASE").is_none() {
        return isolated("native_tests::add_account_tests::a_sign_in_that_nobody_finished_holds_up_no_change", "socket");
    }
    let host = Host::new(pool());
    let account = |name: &str| {
        let mut auth = codex_of(name);
        auth["tokens"]["refresh_token"] = format!("fictional {name} refresh").into();
        auth
    };
    host.add(OTHER, &account("kim"), &Value::Null);
    host.add(SAM, &codex(), &Value::Null);
    finish(host.start("manage", OTHER).0);
    host.sign_in_again(SAM, "second", "?");
    host.change("000000000000000a", (OTHER, 1), (SAM, 1));

    let (sam, kim) = (Target { generation: 4, ..SAM }, Target { generation: 4, ..OTHER });
    let leaves = |generation: u64, answer: &str| {
        let begin = json!({"do":"ownership", "revision":1, "provider":"codex", "step":"begin", "generation":generation, "operation":"000000000000000c", "target":"token_pool"});
        let said: Value = serde_json::from_str(&crate::host::read_said(&host.send(&begin), HANG_GUARD).unwrap()).unwrap();
        assert_eq!(said["managed"], answer, "Codex going back to Token Manager");
    };
    let ana_signs_in = |operation: &str| {
        let mut sign_in = host.sign_in(Provider::Codex, operation);
        assert_eq!(sign_in.say(b""), "O");
        sign_in.client(&account("ana").to_string(), "");
        sign_in
    };
    // The pool's store is busy. Nothing takes the save away while its window is open.
    let mut failed = ana_signs_in("00000000000000a0");
    let held = lock_at(&path().with_extension("lock")).unwrap();
    assert_eq!(failed.say(b"C"), "R");
    drop(held);
    said(&host.send(&switch("000000000000000b", (sam, 1), (kim, 1))), "busy");
    leaves(4, "busy");
    cut_short(failed.socket);
    // Nor does a quota check after that, or another window that closes.
    finish(host.start("check", kim).0);
    let mut again = host.sign_in(Provider::Codex, "00000000000000a1");
    assert_eq!(again.say(b""), "R");
    cut_short(again.socket);
    assert!(failed.home.exists());
    host.change("000000000000000b", (sam, 1), (kim, 1));
    assert!(!failed.home.exists(), "a change left an unfinished sign-in behind");

    // The daemon stops before it hears that this one was saved.
    let mut unheard = ana_signs_in("00000000000000a2");
    assert_eq!(unheard.say(b"C"), "A");
    cut_short(unheard.socket);
    leaves(5, "ok");
    assert!(!unheard.home.exists(), "leaving Account Pool left an unfinished sign-in behind");
}
