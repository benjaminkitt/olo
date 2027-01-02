//! Account Pool through the real programs: the daemon, `oa` and Token Manager. Each story is
//! the first process of a PID namespace. It sees no process of the computer it runs on, and
//! everything it starts ends with it. Claude Code, Codex and Antigravity are stand-ins, and
//! no provider knows their sign-ins. Each start renews the sign-in it finds, as the real
//! programs do. One that finds neither what the last run of the account left nor what the
//! person gave since shows a sign-in lost, or written over by an older one.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../src/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use olo_armada_proto::provider_accounts::{Action, Command as Ask, Conflict, Eligibility, Mode, ModeCause, Phase, Preview, Program, REVISION, Reason};
use olo_armada_proto::{AgentManifest, AgentState, AgentView, AuthLevel, CallerContext, CliKind, EventKind, Request, ResponseData, RpcEnvelope, UserIdentity};
use serde_json::json;

const PROGRAMS: [CliKind; 3] = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity];
const HANG_GUARD: Duration = Duration::from_secs(40);
/// The folder of the run in the namespace.
const ROOT: &str = "OLO_ACCOUNT_POOL_ROOT";

/// The stand-in for each of the programs. It says a version, signs in with what is kept for
/// the person named in `person`, or runs. A run notes the account's folder, the token it
/// found there and the one it left. A sign-in notes its token too. A run that finds its `fails`
/// ends there. One that finds its `job` starts one that goes on for longer than any test.
/// Where `claude.talks` is, Claude Code's has a conversation: it reports its turns by its
/// hooks, hears its messages by `claude-wait` and does as a request for a handoff says. It
/// writes the handoff once it has acknowledged the request and `busy` is gone. One that finds
/// `claude.leaves` after a turn waits until that file is gone, and ends by itself.
const CLIENT: &str = r#"#!/bin/sh
name=@NAME@ root=@ROOT@
case " $* " in
    *" --version "*)
        case $name in claude) echo "2.1.358 (Claude Code)" ;; codex) echo "codex-cli 0.180.0" ;; *) echo 1.6.7 ;; esac
        exit ;;
    *" --help "*) echo "agy login [--no-browser]"; exit ;;
esac
umask 077
case $name in
    claude) folder=${CLAUDE_CONFIG_DIR:-$HOME/.claude} && file=$folder/.credentials.json ;;
    codex) folder=${CODEX_HOME:-$HOME/.codex} && file=$folder/auth.json ;;
    *) folder=$HOME file=$HOME/.gemini/antigravity-cli/antigravity-oauth-token ;;
esac
case "$name $*" in
    "claude auth login" | "codex "*login* | "agy login"*)
        person=$(cat $root/person)
        mkdir -p "${file%/*}"
        sed "s/fictional refresh/& $person$$/" $root/given/$person/$name > "$file"
        [ $name != claude ] || cat $root/given/$person/profile > $CLAUDE_CONFIG_DIR/.claude.json
        echo "given - $person$$" >> $root/$name.starts
        exit ;;
esac
if [ -e "$file" ]; then
    found=$(grep -o "fictional refresh [a-z0-9]*" "$file")
    left="fictional refresh $name$$"
    sed "s/$found/$left/" "$file" > "$file.part" && mv "$file.part" "$file"
    echo "${folder##*/} ${found##* } ${left##* }" >> $root/$name.starts
else
    echo >> $root/$name.ordinary
fi
[ ! -e $root/$name.fails ] || exit 1
if rm $root/$name.job 2> /dev/null; then
    $root/bin/oa job run ${name}s fence -- sleep 600 > /dev/null && echo >> $root/$name.jobs
fi
if [ $name = agy ] && [ -e $root/agy.talks ]; then
    exec /usr/bin/python3 -IB $root/agy.py $root "$@"
fi
if [ $name = claude ] && [ -e $root/claude.talks ]; then
    while [ $# -gt 0 ]; do
        case $1 in --session-id | --resume) session=$2 ;; esac
        shift
    done
    record=$folder/projects/$(pwd | sed 's/[^A-Za-z0-9]/-/g')/$session.jsonl
    mkdir -p "${record%/*}"
    say() { printf '{"type":"%s","sessionId":"%s","cwd":"%s","message":{"role":"%s","content":"%s"}}\n' $1 $session "$PWD" $1 "$2" >> "$record"; }
    hook() {
        printf '{"hook_event_name":"%s","session_id":"%s","transcript_path":"%s","cwd":"%s","source":"startup","prompt":"%s","background_tasks":[]}' $2 $session "$record" "$PWD" "$3" |
            $root/bin/olo-armadad hook $1
    }
    hook claude SessionStart > /dev/null
    heard="Paint the gate." answer="The gate is painted." more=
    while [ -n "$heard" ]; do
        asked=$(echo "$heard" | tr '\n"\\' '   ')
        [ -n "$more" ] || hook claude UserPromptSubmit "$asked" > /dev/null
        say user "$asked"
        say assistant "$answer"
        case $heard in *"oa ack-drain"*)
            $root/bin/oa ack-drain > /dev/null
            echo >> $root/claude.acknowledged
            while [ -e $root/busy ]; do sleep 0.05; done
            say assistant "Handoff: the fence is next." ;;
        esac
        # (The daemon can answer the end of a turn with a message. The turn goes on with it.)
        more=$(hook claude Stop) answer="I have read it."
        if [ -e $root/claude.leaves ]; then
            echo >> $root/claude.turns
            while [ -e $root/claude.leaves ]; do sleep 0.05; done
            exit
        fi
        echo >> $root/claude.turns
        heard=${more:-$(hook claude-wait Stop 2>&1)}
    done
fi
while read -r line; do :; done
"#;

/// Antigravity's stand-in where `agy.talks` is. It has a screen, and a record of its turns
/// where the daemon looks for it, and it takes what is typed. It does as Claude Code's does.
/// Its conversation begins with its first prompt, as the real one's does. It starts with a
/// prompt of its own, and where `agy.paints` is, it gets no further than that. Where
/// `agy.opens` is, it starts without one. It then opens its conversation at the first that
/// comes and gets no further. It ends there if the file becomes `agy.ends`.
const ANTIGRAVITY: &str = r#"
import json, os, sqlite3, subprocess, sys, time, tty, uuid
from pathlib import Path

root, args = Path(sys.argv[1]), sys.argv[2:]
base = Path.home() / '.gemini/antigravity-cli'
talk = args[args.index('--resume') + 1] if '--resume' in args else str(uuid.uuid4())
record = base / 'brain' / talk / '.system_generated/logs/transcript.jsonl'
opened = []

def note(what):
    with (root / ('agy.' + what)).open('a') as out:
        out.write('\n')

def held(what):
    if (root / ('agy.' + what)).exists():
        while (root / ('agy.' + what)).exists():
            time.sleep(0.05)
        if (root / 'agy.ends').exists():
            sys.exit()

def begin():
    for folder in (base / 'presence', base / 'conversations', record.parent):
        folder.mkdir(parents=True, exist_ok=True)
    db = sqlite3.connect(base / 'conversations' / (talk + '.db'))
    opened.extend([(base / 'presence' / (talk + '.lock')).open('w'), db])
    db.execute('CREATE TABLE IF NOT EXISTS trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB)')
    held('opens')
    here = Path.cwd().as_uri().encode()
    db.execute("INSERT OR REPLACE INTO trajectory_metadata_blob VALUES('main', ?)", (b'\x3a' + bytes([len(here)]) + here,))
    db.commit()

def draw(doing, field, foot):
    rule = '─' * 60
    rows = [doing, rule, ('> ' + field).rstrip(), rule, foot + '      auto · Gemini 4 Neon · xhigh']
    os.write(1, ('\033[2J\033[H' + '\r\n'.join(rows) + '\r\n').encode())

def step(**said):
    with record.open('a') as out:
        out.write(json.dumps(said) + '\n')

def turn(asked):
    draw('⣷  Generating...', '', 'esc to cancel')
    if not opened:
        begin()
    step(type='USER_INPUT', content=asked)
    if asked == OWN:
        held('paints')
    if 'oa ack-drain' in asked:
        step(type='PLANNER_RESPONSE', tool_calls=[{'name': 'run_command'}])
        subprocess.run([root / 'bin/oa', 'ack-drain'], stdout=subprocess.DEVNULL)
        note('acknowledged')
        # (Its prompt shows while a command runs, as the real one's does.)
        draw('● Done.', '', '? for shortcuts')
        while (root / 'busy').exists():
            time.sleep(0.05)
        step(type='PLANNER_RESPONSE', content='Handoff: the fence is next.')
    else:
        step(type='PLANNER_RESPONSE', content='I have read it.')
    draw('● Done.', '', '? for shortcuts')
    note('turns')

OWN, field = 'Paint the gate.', ''
tty.setraw(0)
if (root / 'agy.opens').exists():
    draw('', '', '? for shortcuts')
else:
    turn(OWN)
while came := os.read(0, 4096):
    field += came.decode(errors='replace').replace('\033[200~', '').replace('\033[201~', '')
    while '\r' in field:
        asked, field = field.split('\r', 1)
        turn(asked)
    draw('● Done.', field.replace('\n', ' ')[:40], '? for shortcuts')
"#;

/// Runs `test` once more, alone and as the first process of a PID namespace, where it gets
/// a [`Host`]. None anywhere else, once that run has passed.
fn sealed(test: impl Fn()) -> Option<Host> {
    if let Some(root) = std::env::var_os(ROOT) {
        return Some(Host::new(root.into()));
    }
    let (_, name) = std::any::type_name_of_val(&test).split_once("::").expect("pass the test function itself");
    let unshare = |program: &OsStr| {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-current-user", "--pid", "--fork", "--mount-proc", "--kill-child", "--"]).arg(program).stdin(Stdio::null());
        command
    };
    let can = unshare(OsStr::new("true")).output();
    if !can.as_ref().is_ok_and(|can| can.status.success()) {
        println!("not tried: no PID namespace can be made here ({can:?})");
        return None;
    }
    let root = test_dir::TestDir::new("accounts");
    let log = root.join("test.log");
    let file = fs::File::create(&log).unwrap();
    let mut run = unshare(std::env::current_exe().unwrap().as_os_str())
        .args(["--ignored", "--exact", name, "--nocapture", "--test-threads=1"])
        .env(ROOT, &*root)
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .spawn()
        .unwrap();
    let status = test_child::wait(&mut run, Instant::now() + Duration::from_secs(170));
    let said = fs::read_to_string(&log).unwrap();
    assert!(status.success() && said.contains("1 passed"), "{name}, on a host of its own: {status}\n{said}");
    None
}

/// What each program writes as `person` signs in. The stand-in adds a token of its own, since
/// Token Manager takes none twice.
fn give(folder: &Path, person: &str, number: usize) {
    let (user, organization, mail) = (format!("00000000-0000-4000-8000-{number:012}"), "00000000-0000-4000-8000-0000000000b0", format!("{person}@example.invalid"));
    let (access, refresh) = (format!("fictional access {person}"), "fictional refresh");
    let claude = json!({"claudeAiOauth": {"accessToken": access, "refreshToken": refresh, "expiresAt": 1999999999000_i64, "refreshTokenExpiresAt": 1999999999000_i64,
        "scopes": ["user:inference", "user:profile"], "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x", "accountUuid": user, "organizationUuid": organization}});
    let profile = json!({
        "oauthAccount": {"accountUuid": user, "emailAddress": mail, "organizationUuid": organization, "displayName": person, "organizationName": "Studio"},
        "knownAccounts": {&user: {"emailAddress": mail, "organizations": {organization: {"organizationName": "Studio"}}}},
    });
    let (issuer, client, workspace) = ("https://auth.openai.com", "app_EMoamEEZ73f0CkXaXp7hrann", "00000000-0000-4000-8000-0000000000c1");
    let token = |claims: serde_json::Value| format!("fictional.{}.unsigned", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()));
    let account = json!({"chatgpt_account_id": workspace, "chatgpt_user_id": format!("user-{person}"), "chatgpt_plan_type": "pro", "user_id": format!("user-{person}")});
    let id = token(json!({"iss": issuer, "aud": [client], "sub": person, "email": mail, "email_verified": true, "https://api.openai.com/auth": account}));
    let bearer = token(json!({"iss": issuer, "client_id": client, "https://api.openai.com/auth": account}));
    let codex = json!({"auth_mode": "chatgpt", "OPENAI_API_KEY": null, "last_refresh": "2027-01-02T00:53:01.724326618Z",
        "tokens": {"id_token": id, "access_token": bearer, "refresh_token": refresh, "oauth_provenance": {"issuer": issuer, "client_id": client},
            "login_owner_id": format!("fictional sign-in {person}"), "account_id": workspace}});
    let agy =
        json!({"token": {"access_token": access, "token_type": "Bearer", "refresh_token": refresh, "expiry": "2033-01-02T01:58:03.894028261Z"}, "auth_method": "consumer", "id_token_email": mail});
    fs::create_dir_all(folder).unwrap();
    for (name, file) in [("claude", claude), ("profile", profile), ("codex", codex), ("agy", agy)] {
        fs::write(folder.join(name), file.to_string()).unwrap();
    }
}

fn kill(pid: i32, signal: i32) {
    // SAFETY: a signal to a process that this test started.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "{}", std::io::Error::last_os_error());
}

/// A process that the kernel hides from the daemon, as it hides the login services of an
/// account. Its parent is this test, which started the daemon too: so are the processes
/// that a killed run leaves.
fn hidden() -> i32 {
    // SAFETY: the child calls nothing but these three.
    match unsafe { libc::fork() } {
        0 => unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0);
            loop {
                libc::pause();
            }
        },
        child => child,
    }
}

/// Two processes that are no run's: a hidden one whose parent tells where it is from, and
/// one that has ended and that nobody has waited for.
fn unrelated() {
    // SAFETY: each child calls nothing but these.
    unsafe {
        if libc::fork() == 0 {
            if libc::fork() == 0 {
                libc::prctl(libc::PR_SET_DUMPABLE, 0);
            }
            loop {
                libc::pause();
            }
        }
        if libc::fork() == 0 {
            libc::_exit(0);
        }
    }
}

/// A host: the home of its account, Token Manager and the daemon.
struct Host {
    root: PathBuf,
    daemon: Option<Child>,
}

impl Drop for Host {
    fn drop(&mut self) {
        for name in if std::thread::panicking() { &["daemon.log", "pool.log"][..] } else { &[] } {
            let log = fs::read(self.root.join(name)).unwrap_or_default();
            println!("--- {name}\n{}", String::from_utf8_lossy(&log[log.len().saturating_sub(8000)..]));
        }
    }
}

impl Host {
    fn new(root: PathBuf) -> Self {
        // SAFETY: a plain getter.
        assert_eq!(unsafe { libc::getpid() }, 1, "what this host starts would outlive the test");
        for folder in ["bin", "home/.local/bin", "tmp"].into_iter().map(String::from).chain(PROGRAMS.map(|cli| format!("work/{cli:?}"))) {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        fs::DirBuilder::new().mode(0o700).create(root.join("run")).unwrap();
        for (number, person) in ["ana", "kim"].into_iter().enumerate() {
            give(&root.join("given").join(person), person, number + 1);
        }
        for cli in PROGRAMS {
            let client = root.join("home/.local/bin").join(cli.as_str());
            fs::write(&client, CLIENT.replace("@NAME@", cli.as_str()).replace("@ROOT@", root.to_str().unwrap())).unwrap();
            fs::set_permissions(&client, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("agy.py"), ANTIGRAVITY).unwrap();
        let host = Self { root, daemon: None };
        host.install(&built());
        symlink(test_live::program(env!("CARGO_BIN_EXE_oa")), host.root.join("bin/oa")).unwrap();
        symlink(test_live::sibling(&built(), "olo-pool-host"), host.root.join("bin/olo-pool-host")).unwrap();
        host
    }

    /// Puts the daemon's program `build` in place, as an update does.
    fn install(&self, build: &Path) {
        let next = self.root.join("bin/next");
        fs::copy(build, &next).unwrap();
        fs::rename(next, self.root.join("bin/olo-armadad")).unwrap();
    }

    /// Token Manager and the daemon, and a project for each program's agent.
    fn up(&mut self) {
        self.start_pool();
        self.start_daemon();
        for cli in PROGRAMS {
            self.ask(Request::ProjectCreate { name: project(cli), root_cwd: self.work(cli), make_folder: false, accent: None }).unwrap();
        }
    }

    fn work(&self, cli: CliKind) -> String {
        self.root.join(format!("work/{cli:?}")).to_str().unwrap().into()
    }

    fn state(&self) -> PathBuf {
        self.root.join("home/.local/state/olo-armada")
    }

    fn database(&self) -> PathBuf {
        self.state().join("armada.db")
    }

    /// Changes one row of the daemon's database, which no daemon has open.
    fn rewrite(&self, statement: &str, values: [&str; 2]) {
        let script = "import sqlite3, sys\nwith sqlite3.connect(sys.argv[1]) as base:\n    changed = base.execute(sys.argv[2], sys.argv[3:]).rowcount\nsys.exit(changed != 1)";
        let status = Command::new("/usr/bin/python3").args(["-IBc", script]).arg(self.database()).arg(statement).args(values).status().unwrap();
        assert!(status.success(), "{statement} changed no row");
    }

    fn command(&self, program: &str) -> Command {
        let home = self.root.join("home");
        let mut command = Command::new(self.root.join("bin").join(program));
        command
            .env_clear()
            .env("PATH", format!("{}/.local/bin:/usr/bin:/bin", home.display()))
            .env("HOME", &home)
            .env("USER", "olo-test")
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            // (Nothing here reaches a provider, or a port of the computer's own Token Manager.)
            .envs(["HTTP_PROXY", "HTTPS_PROXY", "OLO_POOL_UPSTREAM"].map(|name| (name, "http://127.0.0.1:9")))
            .envs([("OLO_POOL_PORT", "0"), ("OLO_POOL_PROXY_PORT", "0"), ("OLO_POOL_NO_TUNNEL", "1")])
            .env("OLO_POOL_KEYFILE", self.root.join("key"))
            .current_dir(&home)
            .stdin(Stdio::null());
        command
    }

    fn start(&self, program: &str, log: &str, args: &[&str]) -> Child {
        let log = fs::File::options().create(true).append(true).open(self.root.join(log)).unwrap();
        self.command(program).args(args).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap_or_else(|why| panic!("{program}: {why}"))
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + HANG_GUARD;
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    // ---- Token Manager ----

    fn pool(&self) -> PathBuf {
        self.root.join("home/.local/state/olo/pool-host.sock")
    }

    /// The process that serves Token Manager's socket, where one does.
    fn pool_pid(&self) -> Option<i32> {
        let stream = UnixStream::connect(self.pool()).ok()?;
        let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `peer` is as long as `len` says.
        let read = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &mut len) };
        (read == 0).then_some(peer.pid)
    }

    fn start_pool(&self) {
        self.start("olo-pool-host", "pool.log", &["serve"]);
        self.until("Token Manager", || self.pool_pid().is_some());
    }

    fn end_pool(&self, signal: i32) {
        kill(self.pool_pid().expect("Token Manager runs"), signal);
        self.until("Token Manager to end", || self.pool_pid().is_none());
    }

    /// Token Manager gives its place to another process of itself, as its update does.
    fn replace_pool(&self) {
        let mut stream = UnixStream::connect(self.pool()).unwrap();
        stream.write_all(b"{\"do\":\"restart\"}\n").unwrap();
        let mut said = String::new();
        BufReader::new(stream).read_line(&mut said).unwrap();
        assert!(said.contains("\"upgrading\":true"), "{said}");
    }

    // ---- The daemon ----

    fn start_daemon(&mut self) {
        self.daemon = Some(self.start("olo-armadad", "daemon.log", &["daemon"]));
        self.answers();
    }

    fn answers(&mut self) {
        let end = Instant::now() + HANG_GUARD;
        while self.agents(None).is_err() {
            let ended = self.daemon.as_mut().unwrap().try_wait().unwrap();
            assert!(ended.is_none(), "the daemon ended as it started: {ended:?}");
            assert!(Instant::now() < end, "the daemon never answered");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn end_daemon(&mut self, signal: i32) {
        let mut daemon = self.daemon.take().unwrap();
        kill(daemon.id() as i32, signal);
        test_child::wait(&mut daemon, Instant::now() + HANG_GUARD);
    }

    fn ask(&self, request: Request) -> Result<ResponseData, String> {
        // SAFETY: a plain getter.
        let auth_level = AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } };
        let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level };
        let caller = CallerContext { user: Some(user), ..Default::default() };
        let reply = olo_armadad::server::unix_rpc(&self.state().join("armadad.sock"), &RpcEnvelope { id: 1, caller, request })?;
        if reply.ok { Ok(reply.data.unwrap_or(ResponseData::Ok)) } else { Err(reply.error.unwrap_or_default()) }
    }

    /// Asks the daemon to hand over to the program in its place. The stream it opened ends
    /// as that program runs.
    fn update(&mut self) {
        let mut stream = UnixStream::connect(self.state().join("armadad.sock")).unwrap();
        stream.write_all(b"SUBSCRIBE_PUSH\n").unwrap();
        self.agents(None).unwrap();
        kill(self.daemon.as_ref().unwrap().id() as i32, libc::SIGURG);
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        std::io::copy(&mut stream, &mut std::io::sink()).expect("the daemon never handed over");
        self.answers();
    }

    // ---- Accounts ----

    fn accounts(&self, cli: CliKind) -> Program {
        let Ok(ResponseData::ProviderAccounts(all)) = self.ask(Request::ProviderAccounts(Ask::List { revision: REVISION })) else { panic!("no list of accounts") };
        all.programs.into_iter().find(|program| program.cli == cli).unwrap()
    }

    /// The preview of a change. A program that is busy has none yet.
    fn preview(&self, ask: &Ask) -> Preview {
        let end = Instant::now() + HANG_GUARD;
        loop {
            match self.ask(Request::ProviderAccounts(ask.clone())) {
                Ok(ResponseData::ProviderPreview(preview)) => return preview,
                other => assert!(Instant::now() < end, "the change has no preview: {other:?}"),
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// A person's yes to what the preview says.
    fn agree(&self, preview: &Preview) -> Result<ResponseData, String> {
        self.ask(Request::ProviderAccounts(Ask::Confirm { revision: REVISION, cli: preview.cli, operation: preview.operation.clone(), consent: true }))
    }

    /// A change as a person makes it. A program that changed since its preview needs another.
    fn confirm(&self, ask: Ask) {
        self.until("the change to be taken", || self.agree(&self.preview(&ask)).is_ok());
    }

    fn mode(&self, cli: CliKind, target: Mode) {
        self.confirm(Ask::Mode { revision: REVISION, cli, target });
        self.until("the sign-in mode to change", || self.accounts(cli).mode == Some(target));
    }

    fn change_account(&self, cli: CliKind) {
        let next = self.accounts(cli).accounts.into_iter().find(|account| !account.active).expect("another account");
        self.confirm(Ask::Change { revision: REVISION, cli, account: next.id });
    }

    /// Signs `person` in, in a terminal as they do.
    fn add(&self, cli: CliKind, person: &str) {
        fs::write(self.root.join("person"), person).unwrap();
        let (master, slave) = olo_pty::open(&libc::winsize { ws_row: 40, ws_col: 160, ws_xpixel: 0, ws_ypixel: 0 }).unwrap();
        let (mut master, slave) = (fs::File::from(master), fs::File::from(slave));
        let mut oa = self.command("oa").args(["provider", "account", "add", cli.as_str()]).stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave).spawn().unwrap();
        let (mut said, mut answered) = (Vec::new(), 0);
        loop {
            let mut ready = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one descriptor, open through the call.
            let came = unsafe { libc::poll(&mut ready, 1, HANG_GUARD.as_millis() as i32) };
            let mut more = [0; 4096];
            // (Its end is an error: nobody has the other side open.)
            let Some(read) = (came > 0).then(|| master.read(&mut more).ok()).flatten().filter(|read| *read > 0) else { break };
            said.extend_from_slice(&more[..read]);
            let text = String::from_utf8_lossy(&said);
            assert!(!text.contains("Try again?"), "{person} could not sign in to {}: {text}", cli.display_name());
            let asked = text.matches("[y/N]").count();
            if asked > answered {
                master.write_all(b"y").unwrap();
                answered = asked;
            }
        }
        let status = test_child::wait(&mut oa, Instant::now() + HANG_GUARD);
        assert!(status.success(), "{person} could not sign in to {}: {}", cli.display_name(), String::from_utf8_lossy(&said));
    }

    /// Lets Account Pool sign the program in, with ana's account.
    fn pooled(&self, cli: CliKind) {
        self.mode(cli, Mode::AccountPool);
        self.add(cli, "ana");
    }

    // ---- The agents ----

    /// The accounts of the starts so far. Each found the sign-in that the last one left, or
    /// that the person gave since.
    fn starts(&self, cli: CliKind) -> Vec<String> {
        let noted = fs::read_to_string(self.root.join(format!("{}.starts", cli.as_str()))).unwrap_or_default();
        let (mut kept, mut given, mut accounts) = (std::collections::HashMap::new(), "", Vec::new());
        for line in noted.lines() {
            let [folder, found, left] = line.split(' ').collect::<Vec<_>>()[..] else { panic!("{line}") };
            let Some((_, account)) = folder.split_once('-') else {
                given = left;
                continue;
            };
            if let Some(last) = kept.insert(account, left) {
                assert!([last, given].contains(&found), "{} lost the sign-in of its last run:\n{noted}", cli.display_name());
            }
            accounts.push(account.to_owned());
        }
        accounts
    }

    /// The folder of the program's only account.
    fn folder(&self, cli: CliKind) -> PathBuf {
        let folders = fs::read_dir(self.root.join("home/.config/olo/managed").join(cli.as_str())).unwrap();
        folders.map(|entry| entry.unwrap()).find(|entry| !entry.file_name().to_string_lossy().starts_with('.')).expect("the account's folder").path()
    }

    /// The file there with its sign-in.
    fn sign_in(&self, cli: CliKind) -> PathBuf {
        self.folder(cli).join(match cli {
            CliKind::Claude => ".credentials.json",
            CliKind::Codex => "auth.json",
            _ => ".gemini/antigravity-cli/antigravity-oauth-token",
        })
    }

    /// (Without Account Pool, a start finds no sign-in and notes only that.)
    fn begin(&self, cli: CliKind, request: Request) -> Result<(), String> {
        let begun = || self.starts(cli).len() + self.noted(cli, "ordinary");
        let before = begun();
        self.ask(request)?;
        self.until("the program to run", || begun() > before);
        Ok(())
    }

    fn launch(&self, cli: CliKind) {
        let manifest = AgentManifest::minimal(project(cli), "lead", cli, self.work(cli));
        self.begin(cli, Request::AgentUpsert { manifest, start_now: true }).unwrap();
    }

    /// Starts the agent, or gives the refusal.
    fn resume(&self, cli: CliKind) -> Result<(), String> {
        self.begin(cli, Request::AgentStart { tree_id: project(cli), handle: "lead".into() })
    }

    fn stop(&self, cli: CliKind) {
        self.ask(Request::AgentStop { tree_id: project(cli), handle: "lead".into(), tree_subtree: false }).unwrap();
    }

    /// Waits for the last save of a stopped agent's run. A stop is answered without it.
    fn settled(&self, cli: CliKind) {
        let run = self.root.join("home/.config/olo/managed").join(cli.as_str()).join(".writer");
        self.until("the last save to end", || !run.exists());
    }

    fn agents(&self, tree_id: Option<String>) -> Result<Vec<AgentView>, String> {
        match self.ask(Request::AgentList { tree_id, tag: None, include_screens: false })? {
            ResponseData::Agents(agents) => Ok(agents),
            other => panic!("not a list of agents: {other:?}"),
        }
    }

    fn runs(&self, cli: CliKind) -> bool {
        self.agents(Some(project(cli))).unwrap().iter().any(|agent| agent.state.is_live())
    }

    fn again(&self) {
        for cli in PROGRAMS {
            self.stop(cli);
            self.resume(cli).unwrap();
        }
    }

    // ---- Their conversations ----

    /// From its next start, the stand-in has a conversation.
    fn talks(&self, cli: CliKind) {
        fs::write(self.root.join(format!("{}.talks", cli.as_str())), "").unwrap();
    }

    /// The stand-in's next run starts a job, which its agent leaves running.
    fn works(&self, cli: CliKind) {
        fs::write(self.root.join(format!("{}.job", cli.as_str())), "").unwrap();
    }

    /// A person lets the agent begin a new conversation at its next start.
    fn begins_anew(&self, cli: CliKind) {
        self.ask(Request::SessionUse { tree_id: project(cli), handle: "lead".into(), conversation_id: None, conversation_cli: None }).unwrap();
    }

    /// Claude Code deletes its transcripts, as it does a month after their last use.
    fn forgets(&self) {
        let accounts = fs::read_dir(self.root.join("home/.config/olo/managed/claude")).into_iter().flatten().map(|entry| entry.unwrap().path());
        for folder in accounts.chain([self.root.join("home/.claude")]) {
            let _ = fs::remove_dir_all(folder.join("projects"));
        }
    }

    /// How often the stand-in has noted `what`.
    fn noted(&self, cli: CliKind, what: &str) -> usize {
        fs::read_to_string(self.root.join(format!("{}.{what}", cli.as_str()))).unwrap_or_default().lines().count()
    }

    /// The stand-in has ended `turns` turns.
    fn turned(&self, cli: CliKind, turns: usize) {
        self.until("the end of a turn", || self.noted(cli, "turns") >= turns);
    }

    /// How many messages the daemon has given the agent.
    fn given(&self, cli: CliKind) -> usize {
        let kinds = vec![EventKind::MessageGiven];
        let watch = Request::Watch { tree_id: project(cli), since: Some(0), role_cursor: None, kinds, timeout_secs: 0, limit: 1000, ack_seq: None, auto_ack: false, handles: Vec::new(), full: false };
        match self.ask(watch).unwrap() {
            ResponseData::Events { events, .. } => events.len(),
            other => panic!("not a list of events: {other:?}"),
        }
    }

    /// Whether an agent has more to do once it has acknowledged a pause.
    fn busy(&self, busy: bool) {
        let file = self.root.join("busy");
        if busy { fs::write(file, "") } else { fs::remove_file(file) }.unwrap();
    }

    /// The transcripts that changes have saved.
    fn saved(&self) -> Vec<String> {
        let inside = |folder: PathBuf| fs::read_dir(folder).into_iter().flatten().map(|entry| entry.unwrap().path());
        let files = inside(self.state().join("agents")).flat_map(|agent| inside(agent.join("files")));
        let copies = files.filter(|file| file.file_name().is_some_and(|name| name.to_string_lossy().starts_with("account-")) && file.extension() == Some(OsStr::new("txt")));
        copies.map(|copy| fs::read_to_string(copy).unwrap()).collect()
    }

    /// Makes `change`, for which the agent takes a while longer with its handoff after it
    /// has acknowledged the request. Nobody does anything else.
    fn handed_over(&self, cli: CliKind, change: impl FnOnce()) {
        let (acknowledged, saved) = (self.noted(cli, "acknowledged"), self.saved().len());
        self.busy(true);
        change();
        self.until("the agent to acknowledge", || self.noted(cli, "acknowledged") > acknowledged);
        // (Long enough to end a run that isn't waited for.)
        std::thread::sleep(Duration::from_millis(700));
        self.busy(false);
        self.until("the transcript to be saved", || self.saved().len() > saved);
        assert!(self.saved().iter().all(|copy| copy.contains("Handoff: the fence is next.")), "the change cut the handoff off");
    }
}

fn built() -> PathBuf {
    test_live::program(env!("CARGO_BIN_EXE_olo-armadad"))
}

fn project(cli: CliKind) -> String {
    format!("{}s", cli.as_str())
}

/// The supervisors of the runs of `daemon`.
fn supervisors(daemon: u32) -> Vec<i32> {
    let parent = |pid: &str| fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|stat| stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse::<u32>().ok());
    let supervises = |pid: &str| fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| line.split(|byte| *byte == 0).any(|word| word == b"agent-init"));
    let all = fs::read_dir("/proc").unwrap().filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    all.filter(|pid| pid.bytes().all(|byte| byte.is_ascii_digit()) && parent(pid) == Some(daemon) && supervises(pid)).map(|pid| pid.parse().unwrap()).collect()
}

/// The faults: the last save looked at every process of the account and failed for good at
/// one that the kernel hides, or that had ended and nobody had waited for. A run stopped
/// before its first prompt kept its place among the starts. Both refused every later start.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn an_agent_starts_again_however_its_last_run_ended() {
    let Some(mut host) = sealed(an_agent_starts_again_however_its_last_run_ended) else { return };
    unrelated();
    host.up();
    for cli in PROGRAMS {
        host.pooled(cli);
        host.launch(cli);
    }
    host.again();

    // Every run ends with the daemon, and nobody sees how.
    host.end_daemon(libc::SIGKILL);
    host.start_daemon();
    for cli in PROGRAMS {
        host.resume(cli).unwrap();
    }

    for pid in supervisors(host.daemon.as_ref().unwrap().id()) {
        kill(pid, libc::SIGKILL);
    }
    for cli in PROGRAMS {
        host.until("the daemon to see the end", || !host.runs(cli));
        host.resume(cli).unwrap();
    }
}

/// The faults: a Token Manager that ended let go of the account's folder, and the daemon
/// never took it up again. An agent without a first prompt kept the daemon from updating.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn an_agent_keeps_its_account_while_token_manager_is_replaced() {
    let Some(mut host) = sealed(an_agent_keeps_its_account_while_token_manager_is_replaced) else { return };
    host.up();
    for cli in PROGRAMS {
        host.pooled(cli);
        host.launch(cli);
    }
    host.replace_pool();
    host.again();

    host.end_pool(libc::SIGKILL);
    host.start_pool();
    host.again();

    // Set Up's order.
    host.update();
    host.replace_pool();
    host.again();

    // Without Token Manager nobody can tell whose the sign-in is, so nothing starts.
    host.end_pool(libc::SIGTERM);
    for cli in PROGRAMS {
        host.stop(cli);
        let why = host.resume(cli).unwrap_err();
        assert!(why.contains("Token Manager"), "{why}");
    }
    host.start_pool();
    for cli in PROGRAMS {
        host.resume(cli).unwrap();
        host.stop(cli);
        // Nothing of the run is left that would keep another account out.
        host.add(cli, "kim");
    }
}

/// What is still refused: nobody knows how the run ended, and a process that could be one
/// of its own can't be looked at. Started beside it, two programs could renew one sign-in.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_process_that_a_killed_run_may_have_left_is_named_and_waited_for() {
    let Some(mut host) = sealed(a_process_that_a_killed_run_may_have_left_is_named_and_waited_for) else { return };
    host.up();
    host.pooled(CliKind::Claude);
    host.launch(CliKind::Claude);
    let left = hidden();
    host.end_daemon(libc::SIGKILL);
    host.start_daemon();
    let why = host.resume(CliKind::Claude).unwrap_err();
    assert!(why.contains(&format!("process {left}")), "{why}");

    kill(left, libc::SIGKILL);
    host.resume(CliKind::Claude).unwrap();
}

/// The faults: whatever of Account Pool the daemon could not take up ended it as it started,
/// and every agent of the host was gone until somebody repaired it. An agent's job that had
/// ended with the daemon kept the change of its account waiting for good.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn the_daemon_starts_whatever_account_pool_has_left() {
    use CliKind::{Claude, Codex};
    let Some(mut host) = sealed(the_daemon_starts_whatever_account_pool_has_left) else { return };
    host.up();
    host.talks(Claude);
    host.pooled(Claude);
    host.add(Claude, "kim");
    host.pooled(Codex);
    host.launch(Codex);
    host.stop(Codex);
    host.works(Claude);
    host.launch(Claude);
    host.turned(Claude, 1);
    assert_eq!(host.noted(Claude, "jobs"), 1);

    // A change that waits for the agent's handoff. Its record can't be read at first.
    host.busy(true);
    host.change_account(Claude);
    host.end_daemon(libc::SIGKILL);
    host.busy(false);
    let rename = |host: &Host, from, to| host.rewrite("UPDATE account_handoff_v1 SET record = replace(record, ?1, ?2) WHERE program = 'claude' AND instr(record, ?1)", [from, to]);
    let (known, unknown) = ("\"account\":", "\"acc0unt\":");
    rename(&host, known, unknown);
    host.start_daemon();
    host.resume(Claude).unwrap_err();
    host.resume(Codex).unwrap();
    host.stop(Codex);

    // It goes on by itself once Token Manager is there, and the agent comes back with the new
    // account.
    host.end_daemon(libc::SIGKILL);
    rename(&host, unknown, known);
    host.end_pool(libc::SIGTERM);
    host.start_daemon();
    for cli in [Claude, Codex] {
        host.resume(cli).unwrap_err();
    }
    host.start_pool();
    host.until("the agent to come back", || host.starts(Claude).len() == 2);
    let starts = host.starts(Claude);
    assert_ne!(starts[0], starts[1], "it came back with the account it had");
    host.until("the change to end", || matches!(host.accounts(Claude).phase, Phase::Ready));
    host.stop(Claude);

    // The record of a change of its sign-in mode, as a later version wrote it.
    host.end_daemon(libc::SIGKILL);
    let database = host.database();
    let mode = |record: Option<&str>| olo_armada_core::Db::open(&database).unwrap().set_meta("account-mode-claude", record).unwrap();
    mode(Some("{\"written\":\"later\"}"));
    host.start_daemon();
    host.resume(Claude).unwrap_err();
    host.resume(Codex).unwrap();
    host.stop(Codex);
    mode(None);
    host.resume(Claude).unwrap();
    host.stop(Claude);

    // No folder of any run. Token Manager has the sign-ins. The conversation is gone.
    for cli in [Claude, Codex] {
        host.settled(cli);
    }
    host.end_daemon(libc::SIGKILL);
    fs::rename(host.root.join("home/.config/olo/managed"), host.root.join("gone")).unwrap();
    host.start_daemon();
    host.resume(Claude).unwrap_err();
    host.begins_anew(Claude);
    for cli in [Claude, Codex] {
        host.resume(cli).unwrap();
        host.stop(cli);
    }

    // A Token Manager of another version, which understands nothing that it is asked.
    host.end_daemon(libc::SIGKILL);
    host.end_pool(libc::SIGTERM);
    let _ = fs::remove_file(host.pool());
    let other = UnixListener::bind(host.pool()).unwrap();
    std::thread::spawn(move || {
        for mut stream in other.incoming().flatten() {
            let _ = BufReader::new(&stream).read_line(&mut String::new());
            let _ = stream.write_all(b"{\"error\":\"not understood\",\"version\":\"1999.01.01\"}\n");
        }
    });
    host.start_daemon();
    for cli in [Claude, Codex] {
        host.resume(cli).unwrap_err();
    }
    fs::remove_file(host.pool()).unwrap();
    host.start_pool();
    for cli in [Claude, Codex] {
        host.until("Token Manager to be heard", || matches!(host.accounts(cli).phase, Phase::Ready));
        host.resume(cli).unwrap();
    }
}

/// The faults: nothing but a person ended a pause of Claude Code or Antigravity, so a change
/// with nobody there never went on. A change of the sign-in mode ended the agent as soon as
/// it acknowledged, before it had written its handoff, and then left it stopped.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn an_agent_goes_on_through_every_change_of_its_sign_in() {
    let Some(mut host) = sealed(an_agent_goes_on_through_every_change_of_its_sign_in) else { return };
    host.up();
    for (cli, ordinary) in [(CliKind::Claude, Mode::TokenPool), (CliKind::Antigravity, Mode::Direct)] {
        let mode = |host: &Host, target| {
            host.handed_over(cli, || host.confirm(Ask::Mode { revision: REVISION, cli, target }));
            host.until("the sign-in mode to change", || host.accounts(cli).mode == Some(target));
        };
        host.talks(cli);
        host.launch(cli);
        host.turned(cli, 1);

        // It waits for an account, also while the daemon is replaced.
        mode(&host, Mode::AccountPool);
        host.end_daemon(libc::SIGKILL);
        host.start_daemon();
        host.add(cli, "ana");
        host.until("the agent to go on with the account", || host.starts(cli).len() == 1);
        host.turned(cli, 4);

        host.add(cli, "kim");
        host.handed_over(cli, || host.change_account(cli));
        host.until("the agent to come back", || host.starts(cli).len() == 2);
        let starts = host.starts(cli);
        assert_ne!(starts[0], starts[1], "it came back with the account it had");
        host.until("the change to end", || matches!(host.accounts(cli).phase, Phase::Ready));
        host.turned(cli, 7);

        mode(&host, ordinary);
        host.until("the agent to go on without Account Pool", || host.noted(cli, "ordinary") == 2);
    }
}

/// The faults: a change of the sign-in mode that waited for a handoff as the daemon ended, or
/// was updated, stayed at “switching” until a person chose Retry. Where a job of the agent had
/// ended with the daemon, Retry did not help either.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_change_of_the_sign_in_mode_goes_on_in_the_next_daemon() {
    use CliKind::{Antigravity, Claude};
    let Some(mut host) = sealed(a_change_of_the_sign_in_mode_goes_on_in_the_next_daemon) else { return };
    host.up();
    host.works(Antigravity);
    for cli in [Claude, Antigravity] {
        host.talks(cli);
        host.pooled(cli);
        host.launch(cli);
        host.turned(cli, 1);
    }
    assert_eq!(host.noted(Antigravity, "jobs"), 1);
    host.busy(true);
    host.confirm(Ask::Mode { revision: REVISION, cli: Claude, target: Mode::TokenPool });
    host.until("the agent to acknowledge", || host.noted(Claude, "acknowledged") == 1);
    host.update();
    host.busy(false);
    host.until("the sign-in mode to change", || host.accounts(Claude).mode == Some(Mode::TokenPool));

    host.busy(true);
    host.confirm(Ask::Mode { revision: REVISION, cli: Antigravity, target: Mode::Direct });
    host.until("the agent to acknowledge", || host.noted(Antigravity, "acknowledged") == 1);
    host.end_daemon(libc::SIGKILL);
    host.start_daemon();
    host.until("the sign-in mode to change", || host.accounts(Antigravity).mode == Some(Mode::Direct));
    // Its run ended with the daemon, and it goes on all the same.
    host.until("the agent to run again", || host.noted(Antigravity, "ordinary") == 1);
}

/// The faults: a daemon on which nothing had run yet did not know where the transcript of an
/// agent at rest is, so the sign-in mode never changed. Where Claude Code had deleted that
/// transcript, it never changed either, and a change of the account kept the whole project
/// from ever starting again. An agent whose program had ended by itself, before a change of
/// the account or while the change waited for it, could not start afterward, because its
/// transcript stayed with the old account.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn an_agent_at_rest_keeps_no_change_waiting() {
    use CliKind::{Claude, Codex};
    let Some(mut host) = sealed(an_agent_at_rest_keeps_no_change_waiting) else { return };
    host.up();
    host.talks(Claude);
    host.pooled(Claude);
    host.launch(Claude);
    host.turned(Claude, 1);
    host.stop(Claude);
    host.end_daemon(libc::SIGKILL);
    host.start_daemon();
    host.mode(Claude, Mode::TokenPool);
    assert_eq!(host.saved().len(), 1, "the agent's next session has no transcript to read");

    host.pooled(Claude);
    host.resume(Claude).unwrap();
    host.turned(Claude, 3);
    host.stop(Claude);
    host.forgets();
    host.add(Claude, "kim");

    // One agent's program ends by itself before the change, another's while the change waits for it.
    let leaves = host.root.join("claude.leaves");
    for (handle, before) in [("pat", true), ("sam", false)] {
        let (tree_id, handle) = (project(Codex), handle.to_owned());
        let agent = || host.agents(Some(project(Codex))).unwrap().into_iter().find(|agent| agent.handle == handle).unwrap();
        fs::write(&leaves, "").unwrap();
        let turns = host.noted(Claude, "turns");
        let manifest = AgentManifest::minimal(tree_id.clone(), handle.clone(), Claude, host.work(Codex));
        host.begin(Claude, Request::AgentUpsert { manifest, start_now: true }).unwrap();
        host.turned(Claude, turns + 1);
        host.until("its conversation to be confirmed", || agent().lineage.conversation_id.is_some() && !agent().lineage.fresh_unconfirmed);
        if before {
            fs::remove_file(&leaves).unwrap();
            host.until("its program to end", || !agent().state.is_live());
        }
        host.change_account(Claude);
        if !before {
            host.until("the change to wait for it", || matches!(agent().state, AgentState::Paused { .. }));
            fs::remove_file(&leaves).unwrap();
        }
        host.until("the change to end", || matches!(host.accounts(Claude).phase, Phase::Ready));
        host.begin(Claude, Request::AgentStart { tree_id: tree_id.clone(), handle: handle.clone() }).unwrap();
        let starts = host.starts(Claude);
        assert_ne!(starts[starts.len() - 2], starts[starts.len() - 1], "it runs with the account it had");
        let told = format!("You are taking over as {handle}.");
        let said = || agent().lineage.transcript_path.and_then(|path| fs::read_to_string(path).ok()).unwrap_or_default();
        host.until("its next session to be told of its transcript", || said().contains(&told));
        host.ask(Request::AgentStop { tree_id, handle, tree_subtree: false }).unwrap();
    }
    // A person decides about a conversation that is gone.
    host.resume(Claude).unwrap_err();
    host.begins_anew(Claude);
    let turns = host.noted(Claude, "turns");
    host.resume(Claude).unwrap();
    host.turned(Claude, turns + 1);
    host.stop(Claude);
    host.forgets();
    host.mode(Claude, Mode::TokenPool);
    host.resume(Claude).unwrap();
    host.stop(Claude);

    // A project that an earlier release held for such a transcript.
    host.end_daemon(libc::SIGKILL);
    host.rewrite("INSERT INTO account_hold_v1 VALUES(?1, '', ?2, 0)", [&project(Claude), "0123456789abcdef"]);
    host.start_daemon();
    host.resume(Claude).unwrap();
}

/// The fault: a running agent whose transcript could not be saved kept every agent of its
/// project from starting, whichever program it ran, and Providers listed no account.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_transcript_that_cannot_be_saved_keeps_only_its_agent_waiting() {
    use CliKind::{Antigravity, Claude};
    let Some(mut host) = sealed(a_transcript_that_cannot_be_saved_keeps_only_its_agent_waiting) else { return };
    host.up();
    host.talks(Claude);
    host.pooled(Claude);
    host.add(Claude, "kim");
    host.launch(Claude);
    host.turned(Claude, 1);
    host.busy(true);
    host.change_account(Claude);
    host.until("the agent to acknowledge", || host.noted(Claude, "acknowledged") == 1);
    host.forgets();
    host.busy(false);
    host.until("the change to end", || matches!(host.accounts(Claude).phase, Phase::Ready));
    assert_eq!(host.accounts(Claude).accounts.len(), 2);

    let peer = AgentManifest::minimal(project(Claude), "peer", Antigravity, host.work(Claude));
    host.begin(Antigravity, Request::AgentUpsert { manifest: peer, start_now: true }).unwrap();
    // A person decides about the conversation that is gone.
    host.resume(Claude).unwrap_err();
    host.begins_anew(Claude);
    host.resume(Claude).unwrap();
    let starts = host.starts(Claude);
    assert_ne!(starts[0], starts[1], "it runs with the account it had");
}

/// The faults: one agent that had no message yet kept every change of its program from being
/// made, also in another project and after it was stopped. Once a change of the sign-in mode
/// waited, an agent that somebody removed or added kept it waiting for good. Providers told
/// the person to close other clients, whatever the change waited for.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_change_goes_by_the_agents_there_are_and_says_what_stops_it() {
    use CliKind::{Claude, Codex};
    let Some(mut host) = sealed(a_change_goes_by_the_agents_there_are_and_says_what_stops_it) else { return };
    let other = project(Codex);
    let agent = |host: &Host, handle: &str| AgentManifest::minimal(project(Codex), handle, Claude, host.work(Codex));
    host.up();
    host.pooled(Claude);
    host.add(Claude, "kim");
    let pat = agent(&host, "pat");
    host.begin(Claude, Request::AgentUpsert { manifest: pat, start_now: true }).unwrap();

    let next = host.accounts(Claude).accounts.into_iter().find(|account| !account.active).unwrap().id;
    let changes = [Ask::Mode { revision: REVISION, cli: Claude, target: Mode::TokenPool }, Ask::Change { revision: REVISION, cli: Claude, account: next }];
    for change in &changes {
        let preview = host.preview(change);
        let named: Vec<_> = preview.affected.iter().filter(|row| matches!(row.conflicts[..], [Conflict::Unconfirmed])).map(|row| row.handle.as_str()).collect();
        assert_eq!(named, ["pat"]);
        host.agree(&preview).unwrap_err();
    }
    host.ask(Request::AgentStop { tree_id: other.clone(), handle: "pat".into(), tree_subtree: false }).unwrap();
    for change in &changes {
        assert!(host.preview(change).affected.iter().all(|row| row.conflicts.is_empty()), "a stopped agent stands in the way");
    }

    host.talks(Claude);
    host.launch(Claude);
    host.turned(Claude, 1);
    host.busy(true);
    let [mode, _] = changes;
    host.confirm(mode);
    host.until("the agent to acknowledge", || host.noted(Claude, "acknowledged") == 1);
    host.ask(Request::AgentPrune { tree_id: other, handle: "pat".into(), agent_id: None }).unwrap();
    let sue = agent(&host, "sue");
    host.ask(Request::AgentUpsert { manifest: sue, start_now: false }).unwrap();

    host.end_pool(libc::SIGKILL);
    host.busy(false);
    host.until("the change to say what stops it", || {
        let program = host.accounts(Claude);
        program.fault && program.mode_failure.is_some_and(|failure| matches!(failure.cause, ModeCause::TokenManager))
    });
    host.start_pool();
    host.until("the sign-in mode to change", || {
        let program = host.accounts(Claude);
        if let (Some(_), Some(operation)) = (&program.mode_failure, program.change_id) {
            let _ = host.ask(Request::ProviderAccounts(Ask::Retry { revision: REVISION, cli: Claude, operation }));
        }
        program.mode == Some(Mode::TokenPool)
    });
    host.until("the agent to run again", || host.noted(Claude, "ordinary") == 1);
}

/// The faults: Antigravity's conversation begins with its first prompt. Where it or the daemon
/// ended around then, as the agent came back with the next account, the change never ended.
/// Every start of the program was refused, and Retry did not help.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn antigravity_comes_back_after_a_start_that_was_cut_off() {
    use CliKind::{Antigravity, Codex};
    let Some(mut host) = sealed(antigravity_comes_back_after_a_start_that_was_cut_off) else { return };
    let lead = |host: &Host| host.agents(Some(project(Antigravity))).unwrap().remove(0).lineage;
    let ends = host.root.join("agy.ends");
    host.up();
    host.talks(Antigravity);
    host.pooled(Antigravity);
    host.add(Antigravity, "kim");
    host.launch(Antigravity);
    // That prompt is the daemon's first message, or somebody else was quicker.
    for (quicker, daemon_ends) in [(false, true), (false, false), (true, true), (true, false)] {
        host.until("its conversation to be known", || lead(&host).conversation_id.is_some());
        let (before, given, starts) = (lead(&host).conversation_id, host.given(Antigravity), host.starts(Antigravity).len());
        let hold = host.root.join(if quicker { "agy.paints" } else { "agy.opens" });
        fs::write(&hold, "").unwrap();
        host.change_account(Antigravity);
        if quicker {
            host.until("the next conversation to be known", || lead(&host).conversation_id.is_some_and(|id| Some(id) != before));
        } else {
            // (The request to pause was the first of the two.)
            host.until("the agent to have its message", || host.given(Antigravity) == given + 2);
        }
        let next = lead(&host).conversation_id;
        if daemon_ends {
            host.end_daemon(libc::SIGKILL);
            fs::remove_file(&hold).unwrap();
            host.start_daemon();
        } else {
            fs::rename(&hold, &ends).unwrap();
        }
        host.until("the change to end", || matches!(host.accounts(Antigravity).phase, Phase::Ready));
        assert_eq!(host.starts(Antigravity).len(), starts + 1, "its message ran again without anybody asking");

        // Another agent of the program can start. So can this one, and it has its message.
        let (tree_id, handle) = (project(Codex), String::from("peer"));
        let manifest = AgentManifest::minimal(tree_id.clone(), handle.clone(), Antigravity, host.work(Codex));
        host.begin(Antigravity, Request::AgentUpsert { manifest, start_now: true }).unwrap();
        host.ask(Request::AgentStop { tree_id: tree_id.clone(), handle: handle.clone(), tree_subtree: false }).unwrap();
        host.ask(Request::AgentPrune { tree_id, handle, agent_id: None }).unwrap();
        host.resume(Antigravity).unwrap();
        let said = || lead(&host).transcript_path.and_then(|path| fs::read_to_string(path).ok()).unwrap_or_default();
        host.until("the message in its conversation", || said().contains("You are taking over as lead."));
        assert!(!quicker || lead(&host).conversation_id == next, "it left the conversation that it had begun");
        // (The daemon notes that a moment later. The next round must not count it as its own.)
        host.until("the daemon to note it as given", || host.given(Antigravity) == given + 3 - usize::from(quicker));
        let _ = fs::remove_file(&ends);
    }
}

/// The faults: a hidden process, or one that nobody had waited for, kept the change of the
/// sign-in mode at “switching” for good, and so did a last save that had failed. Retry did
/// not help.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_return_to_token_manager_ends_whatever_else_runs_there() {
    let Some(mut host) = sealed(a_return_to_token_manager_ends_whatever_else_runs_there) else { return };
    unrelated();
    host.up();
    host.talks(CliKind::Claude);
    for cli in PROGRAMS {
        host.pooled(cli);
        host.launch(cli);
    }
    host.turned(CliKind::Claude, 1);
    for cli in [CliKind::Codex, CliKind::Antigravity] {
        host.stop(cli);
        host.resume(cli).unwrap();
    }
    // Their last saves fail. One of the two can't be made later either.
    host.end_pool(libc::SIGKILL);
    for cli in [CliKind::Codex, CliKind::Antigravity] {
        host.stop(cli);
    }
    fs::write(host.sign_in(CliKind::Codex), "{\"tokens\":").unwrap();
    host.start_pool();
    let back = |cli| host.mode(cli, if cli == CliKind::Antigravity { Mode::Direct } else { Mode::TokenPool });
    back(CliKind::Codex);
    back(CliKind::Antigravity);
    back(CliKind::Claude);
    // The agent that ran goes on without Account Pool. The two that somebody had stopped stay so.
    host.until("the agent to run again", || host.noted(CliKind::Claude, "ordinary") == 1);
    assert!(!host.runs(CliKind::Codex) && !host.runs(CliKind::Antigravity), "an agent was started that somebody had stopped");
}

/// The fault: a run whose sign-in nobody could save stayed on Token Manager's record. The
/// refusal of the next start said to sign in again, and each sign-in was refused too.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_sign_in_that_cannot_be_saved_gives_way_to_a_new_one() {
    let Some(mut host) = sealed(a_sign_in_that_cannot_be_saved_gives_way_to_a_new_one) else { return };
    host.up();
    for cli in PROGRAMS {
        host.pooled(cli);
        host.launch(cli);
        host.stop(cli);
        let file = host.sign_in(cli);
        let refused = |host: &Host, left: &[u8]| {
            let why = host.resume(cli).unwrap_err();
            assert!(why.contains("Sign in to that account again"), "{why}");
            let marked = host.accounts(cli).accounts.iter().any(|account| account.active && matches!(account.eligibility, Eligibility::Rejected));
            assert!(marked, "Providers doesn't say which account needs a new sign-in");
            assert_eq!(fs::read(&file).unwrap(), left, "the refused start wrote over what it found");
            host.add(cli, "ana");
            host.resume(cli).unwrap();
        };
        // The folder is put back as a backup kept it. Its sign-in has been renewed since.
        let backup = [file.clone(), host.folder(cli).join(".revision")].map(|path| (fs::read(&path).unwrap(), path));
        host.resume(cli).unwrap();
        host.stop(cli);
        host.settled(cli);
        for (bytes, path) in &backup {
            fs::write(path, bytes).unwrap();
        }
        refused(&host, &backup[0].0);
        // The program's last write stops half-way.
        fs::write(&file, "{\"tokens\":").unwrap();
        host.stop(cli);
        refused(&host, b"{\"tokens\":");
        host.stop(cli);
    }

    // A change of account goes on once the person has signed in again.
    host.talks(CliKind::Claude);
    let file = host.sign_in(CliKind::Claude);
    host.add(CliKind::Claude, "kim");
    host.resume(CliKind::Claude).unwrap();
    host.turned(CliKind::Claude, 1);
    fs::write(file, "{\"tokens\":").unwrap();
    host.change_account(CliKind::Claude);
    host.until("the change to ask for a new sign-in", || {
        let program = host.accounts(CliKind::Claude);
        matches!(program.reason, Some(Reason::SaveFailed)) && program.actions.iter().any(|action| matches!(action, Action::Add))
    });
    let before = host.starts(CliKind::Claude);
    host.add(CliKind::Claude, "ana");
    host.until("the agent to come back", || host.starts(CliKind::Claude).len() > before.len());
    assert_ne!(host.starts(CliKind::Claude).last(), before.last(), "it came back with the account it had");
}

/// The faults: the agent's program ended twice as it came back with the next account. A Retry
/// that was refused then gave no reason, and every later one met the ended terminal.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_retry_says_what_stops_it_and_works_once_that_is_put_right() {
    use CliKind::Claude;
    let Some(mut host) = sealed(a_retry_says_what_stops_it_and_works_once_that_is_put_right) else { return };
    host.up();
    host.talks(Claude);
    host.pooled(Claude);
    host.add(Claude, "kim");
    host.launch(Claude);
    host.turned(Claude, 1);
    let fails = host.root.join("claude.fails");
    fs::write(&fails, "").unwrap();
    host.change_account(Claude);
    let says = |words: &str| host.accounts(Claude).stuck.is_some_and(|why| why.contains(words));
    host.until("Providers to say that it ended twice", || says("ended twice"));
    fs::remove_file(fails).unwrap();
    // (A Retry during one of the daemon's own looks is lost. The reason stays, and a person asks again.)
    let retry_while = |reason: &str| {
        let program = host.accounts(Claude);
        if let (Some(why), Some(operation)) = (program.stuck, program.change_id)
            && why.contains(reason)
        {
            let _ = host.ask(Request::ProviderAccounts(Ask::Retry { revision: REVISION, cli: Claude, operation }));
        }
    };

    // By now the sign-in in the next account's folder is damaged.
    let starts = host.starts(Claude);
    let folder = format!("home/.config/olo/managed/claude/{}-{}", host.accounts(Claude).generation.unwrap(), starts.last().unwrap());
    let file = host.root.join(folder).join(".credentials.json");
    let whole = fs::read(&file).unwrap();
    fs::write(&file, "{\"tokens\":").unwrap();
    host.until("Providers to name the sign-in", || {
        retry_while("ended twice");
        says("Sign in to that account again")
    });
    fs::write(&file, whole).unwrap();
    host.until("the agent to come back", || {
        retry_while("Sign in to that account again");
        host.starts(Claude).len() > starts.len()
    });
    host.until("the change to end", || matches!(host.accounts(Claude).phase, Phase::Ready));
}

/// A build from before an unprompted run could be handed over would end at its start with
/// such a run, and every agent of the host with it. It isn't given the daemon's place.
#[test]
#[ignore = "live: the daemon, Token Manager and stand-in programs in a PID namespace"]
fn a_build_that_cannot_take_an_unprompted_run_is_refused() {
    let Some(mut host) = sealed(a_build_that_cannot_take_an_unprompted_run_is_refused) else { return };
    host.up();
    host.pooled(CliKind::Claude);
    host.launch(CliKind::Claude);

    let mut older = fs::read(built()).unwrap();
    let section = b".olo.account.unsettled\0";
    let at = older.windows(section.len()).position(|bytes| bytes == section).expect("the build says that it takes such a run");
    older[at + 1] = b'x';
    let build = host.root.join("older");
    fs::write(&build, older).unwrap();
    fs::set_permissions(&build, fs::Permissions::from_mode(0o755)).unwrap();
    host.install(&build);
    kill(host.daemon.as_ref().unwrap().id() as i32, libc::SIGURG);
    host.until("the daemon to decide", || fs::read_to_string(host.root.join("daemon.log")).unwrap().contains("Keeping the running daemon"));
    assert!(host.runs(CliKind::Claude), "the refused update ended the agent");

    // The run goes along once the build can take it.
    host.install(&built());
    host.update();
    assert!(host.runs(CliKind::Claude));
    host.stop(CliKind::Claude);
    host.resume(CliKind::Claude).unwrap();
}

/// A host as an earlier release leaves it: a start refused for good, a Token Manager that
/// let go of a run, and an account change that kept that release from starting at all.
#[test]
#[ignore = "live: the daemon that OLO_ARMADA_RELEASED_DAEMON names, then this one, in a PID namespace"]
fn a_host_that_an_earlier_release_left_stuck_comes_right() {
    let Some(released) = std::env::var_os("OLO_ARMADA_RELEASED_DAEMON").filter(|path| !path.is_empty()) else {
        println!("not tried: OLO_ARMADA_RELEASED_DAEMON names no released daemon");
        return;
    };
    let Some(mut host) = sealed(a_host_that_an_earlier_release_left_stuck_comes_right) else { return };
    host.install(Path::new(&released));
    host.up();
    host.talks(CliKind::Claude);
    for cli in PROGRAMS {
        host.pooled(cli);
    }
    host.add(CliKind::Claude, "kim");
    unrelated();
    for cli in PROGRAMS {
        host.launch(cli);
    }
    host.stop(CliKind::Antigravity);
    host.turned(CliKind::Claude, 1);
    host.change_account(CliKind::Claude);
    host.end_pool(libc::SIGKILL);
    host.start_pool();
    host.stop(CliKind::Codex);
    for cli in [CliKind::Codex, CliKind::Antigravity] {
        // (The release may refuse it. That is how the host is stuck.)
        if host.resume(cli).is_ok() {
            host.stop(cli);
        }
    }
    host.end_daemon(libc::SIGKILL);

    host.install(&built());
    host.start_daemon();
    host.until("Claude Code to come back with the other account", || host.starts(CliKind::Claude).len() == 2);
    for cli in [CliKind::Codex, CliKind::Antigravity] {
        host.resume(cli).unwrap();
    }
    host.until("the change to end", || matches!(host.accounts(CliKind::Claude).phase, Phase::Ready));
    host.again();
}
