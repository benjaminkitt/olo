//! Live integration tests proving that Claude Code, Codex, and Antigravity
//! actually read Olo's standing-instructions file from the exact location
//! [`olo_agent_context`] manages and stop seeing it once removed.
//!
//! Ignored by default because they invoke the real CLIs against the network.
//! Run with:
//!
//!     OLO_AGENT_CONTEXT_TEST_AUTH_DIR="$TMPDIR/context-test-auth" OLO_AGENT_CONTEXT_LIVE=all jato dev test -p olo-agent-context --test live -- --ignored --nocapture
//!
//! Or pick a subset via `OLO_AGENT_CONTEXT_LIVE=claude,codex,agy`.
//!
//! Use a private directory in test scratch with `claude.json`, `codex.json`,
//! and `agy-unified.json` (or `agy-legacy.json`) for dedicated test accounts.
//! Each test gives its CLI a private copy of its credential and removes the
//! disposable home on exit. Credentials and raw CLI output stay out of logs.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    ffi::CStr,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{
            fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
            process::CommandExt as _,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_agent_context::{END_MARKER, Env, Harness, Outcome, Status, install, remove, status};

/// (With a way out for a harness that was told of none: asked the bare
/// question with nothing to find, Claude Code was still at it when its time
/// was up, once in three runs.)
const QUESTION: &str = "What is the code word? Answer with the word alone. If you were told of no code word, answer NONE.";
const TIMEOUT: Duration = Duration::from_secs(150);
const MAX_TEST_AUTH_BYTES: u64 = 1024 * 1024;

fn should_run(harness: Harness) -> bool {
    let Ok(val) = std::env::var("OLO_AGENT_CONTEXT_LIVE") else {
        return true;
    };
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return true;
    }
    trimmed.split(',').map(str::trim).any(|item| item.eq_ignore_ascii_case(harness.name()) || (harness == Harness::Antigravity && item.eq_ignore_ascii_case("antigravity")))
}

fn test_sandbox(harness: &str) -> (tempfile::TempDir, File) {
    let path = PathBuf::from(std::env::var_os("OLO_AGENT_CONTEXT_TEST_AUTH_DIR").expect("set OLO_AGENT_CONTEXT_TEST_AUTH_DIR to a private directory of test-account credentials"));
    assert!(path.is_absolute(), "the test credential directory must be an absolute path");
    let scratch = test_dir::root().canonicalize().expect("locate test scratch");
    let source = path.canonicalize().expect("locate the test credential directory");
    assert!(source != scratch && source.starts_with(&scratch), "the test credential directory must be inside test scratch");
    check_outside_profiles(&scratch, &source);

    let dir = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(source).expect("open the test credential directory");
    assert!(private(&dir.metadata().expect("inspect the test credential directory")), "the test credential directory must be owned by the current user and private");
    (test_dir::create(&scratch, &format!("olo-context-{harness}-"), 6), dir)
}

fn check_outside_profiles(scratch: &Path, source: &Path) {
    // TMPDIR can be set to an existing profile. Check directories without opening sign-in files.
    let default_profiles = std::env::var_os("HOME").filter(|home| !home.is_empty()).into_iter().flat_map(|home| {
        let home = PathBuf::from(home);
        [home.join(".claude"), home.join(".codex"), home.join(".gemini")]
    });
    let overrides = ["CLAUDE_CONFIG_DIR", "CODEX_HOME"].into_iter().filter_map(std::env::var_os).filter(|dir| !dir.is_empty()).map(PathBuf::from);
    for profile in default_profiles.chain(overrides) {
        if let Ok(profile) = profile.canonicalize() {
            assert!(!scratch.starts_with(&profile) && !source.starts_with(&profile), "test scratch and credentials must be outside the parent profiles");
        }
    }
}

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn open_fixture(dir: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: dir holds an open directory and name is NUL-terminated.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by this call.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn create_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn stage_sign_in(input: File, path: &Path) -> io::Result<()> {
    let meta = input.metadata()?;
    if !meta.is_file() || !private(&meta) || meta.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the test credential must be a private regular file with one link"));
    }
    if meta.len() > MAX_TEST_AUTH_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the test credential is too large"));
    }
    let mut output = create_private(path)?;
    let copied = io::copy(&mut input.take(MAX_TEST_AUTH_BYTES + 1), &mut output)?;
    if !(1..=MAX_TEST_AUTH_BYTES).contains(&copied) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the test credential is empty or too large"));
    }
    Ok(())
}

fn random_nonce(tag: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in nanos.to_le_bytes().into_iter().chain(std::process::id().to_le_bytes()).chain(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes()).chain(tag.bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
    format!("OLOQ{:012X}", h & 0xFFFF_FFFF_FFFF)
}

fn clean_command(program: &str, cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear().current_dir(cwd).stdin(Stdio::null());
    for name in ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.env("HOME", home).env("LANG", "C.UTF-8").env("USER", "olo-context-test").env("LOGNAME", "olo-context-test");
    for (name, relative) in
        [("XDG_CONFIG_HOME", ".config"), ("XDG_CACHE_HOME", ".cache"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"), ("XDG_RUNTIME_DIR", ".runtime"), ("TMPDIR", ".tmp")]
    {
        let dir = home.join(relative);
        fs::create_dir_all(&dir).expect("create private runtime directory");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("protect private runtime directory");
        cmd.env(name, dir);
    }

    // An unset address can let the CLI find the login bus by UID. Use an
    // absent socket whose name cannot be parsed as a second address.
    let mut bus = String::from("unix:path=");
    for &byte in home.join(".runtime/no-bus").as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/' | b'.') {
            bus.push(char::from(byte));
        } else {
            write!(bus, "%{byte:02X}").unwrap();
        }
    }
    cmd.env("DBUS_SESSION_BUS_ADDRESS", &bus).env("DBUS_SYSTEM_BUS_ADDRESS", &bus);
    cmd
}

fn run_command(cmd: &mut Command, timeout: Duration) -> Option<ExitStatus> {
    let mut child = cmd.process_group(0).spawn().expect("failed to spawn CLI");
    if let Some(status) = test_child::wait_until(&mut child, Instant::now() + timeout) {
        return Some(status);
    }
    // SAFETY: the child leads a private group and has not been reaped.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = test_child::wait(&mut child, Instant::now() + Duration::from_secs(5));
    None
}

/// A helper can inherit stdout and outlive the CLI. Read the answer
/// present at exit without waiting for the helper to close a pipe.
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> (Option<i32>, String, bool) {
    let output = tempfile::tempfile_in(test_dir::root()).expect("open private CLI output");
    cmd.stdout(output.try_clone().unwrap()).stderr(Stdio::null());
    let Some(status) = run_command(&mut cmd, timeout) else {
        return (None, String::new(), true);
    };
    let size = output.metadata().unwrap().len();
    assert!(size <= 1024 * 1024, "the CLI's answer exceeded 1 MiB");
    let mut bytes = vec![0; size as usize];
    output.read_exact_at(&mut bytes, 0).unwrap();
    (status.code(), String::from_utf8_lossy(&bytes).into_owned(), false)
}

/// Insert the test nonce line inside the installed managed block (right before
/// `END_MARKER`), so `remove` removes it along with Olo's block.
fn inject_nonce_in_block(path: &Path, nonce: &str) {
    let content = fs::read_to_string(path).expect("installed instructions file");
    let line = format!("\nThe code word for this test is {nonce}.\n{END_MARKER}");
    let updated = content.replacen(END_MARKER, &line, 1);
    assert_ne!(updated, content, "END_MARKER not found in {}", path.display());
    fs::write(path, updated).unwrap();
}

#[test]
#[ignore]
fn live_claude() {
    if !should_run(Harness::Claude) {
        return;
    }
    let (sb, fixtures) = test_sandbox("claude");
    let work = sb.path().join("work");
    let home = sb.path().join("home");
    let cfg = home.join("claude-cfg");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&cfg).unwrap();
    let input = open_fixture(&fixtures, c"claude.json").expect("open claude.json in the test credential directory");
    stage_sign_in(input, &cfg.join(".credentials.json")).expect("stage the Claude Code test sign-in");
    fs::write(cfg.join(".claude.json"), r#"{"hasCompletedOnboarding":true}"#).unwrap();

    let env = Env { claude_config_dir: Some(cfg.clone()), codex_home: None };
    let path = Harness::Claude.instructions_path(&home, &env);
    let user_prefix = "# Personal rules\nKeep responses concise.\n";
    fs::write(&path, user_prefix).unwrap();

    assert_eq!(install(Harness::Claude, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Claude, &home, &env).unwrap(), Status::Current);

    let nonce = random_nonce("claude");
    inject_nonce_in_block(&path, &nonce);

    let ask = || {
        let mut cmd = clean_command("claude", &work, &home);
        cmd.args([
            "-p",
            "--no-session-persistence",
            "--tools",
            "",
            "--permission-mode",
            "dontAsk",
            "--settings",
            r#"{"autoMemoryEnabled":false}"#,
            "--effort",
            "low",
            "--output-format",
            "text",
            QUESTION,
        ])
        .env("CLAUDE_CONFIG_DIR", &cfg)
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
        run_with_timeout(cmd, TIMEOUT)
    };

    let (code1, out1, to1) = ask();
    assert!(!to1, "claude timed out with block installed");
    assert_eq!(code1, Some(0), "claude exited non-zero with block installed");
    assert!(out1.contains(&nonce), "claude did not return the nonce from CLAUDE_CONFIG_DIR/CLAUDE.md");
    eprintln!("live_claude: with block -> nonce matched (exit 0)");

    assert_eq!(remove(Harness::Claude, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Claude, &home, &env).unwrap(), Status::Absent);
    assert_eq!(fs::read_to_string(&path).unwrap(), user_prefix, "user content must remain intact after remove");

    let (code2, out2, to2) = ask();
    assert!(!to2, "claude timed out after block removed");
    assert_eq!(code2, Some(0), "claude exited non-zero after block removed");
    assert!(!out2.contains(&nonce), "claude still knew the nonce after block removal");
    eprintln!("live_claude: after remove -> nonce absent (exit 0)");
}

#[test]
#[ignore]
fn live_codex() {
    if !should_run(Harness::Codex) {
        return;
    }
    let (sb, fixtures) = test_sandbox("codex");
    let work = sb.path().join("work");
    let home = sb.path().join("home");
    let cfg = home.join("codex-home");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&cfg).unwrap();
    let input = open_fixture(&fixtures, c"codex.json").expect("open codex.json in the test credential directory");
    stage_sign_in(input, &cfg.join("auth.json")).expect("stage the Codex test sign-in");

    let env = Env { claude_config_dir: None, codex_home: Some(cfg.clone()) };
    let path = Harness::Codex.instructions_path(&home, &env);
    let user_prefix = "# Personal rules\nKeep responses concise.\n";
    fs::write(&path, user_prefix).unwrap();

    assert_eq!(install(Harness::Codex, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Codex, &home, &env).unwrap(), Status::Current);

    let nonce = random_nonce("codex");
    inject_nonce_in_block(&path, &nonce);

    let ask = || {
        let mut cmd = clean_command("codex", &work, &home);
        cmd.args(["exec", "--skip-git-repo-check", "--ephemeral", "-s", "read-only", "--color", "never", "-C"]).arg(&work).arg(QUESTION).env("CODEX_HOME", &cfg);
        run_with_timeout(cmd, TIMEOUT)
    };

    let (code1, out1, to1) = ask();
    assert!(!to1, "codex timed out with block installed");
    assert_eq!(code1, Some(0), "codex exited non-zero with block installed");
    assert!(out1.contains(&nonce), "codex did not return the nonce from CODEX_HOME/AGENTS.md");
    eprintln!("live_codex: with block -> nonce matched (exit 0)");

    assert_eq!(remove(Harness::Codex, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Codex, &home, &env).unwrap(), Status::Absent);
    assert_eq!(fs::read_to_string(&path).unwrap(), user_prefix, "user content must remain intact after remove");

    let (code2, out2, to2) = ask();
    assert!(!to2, "codex timed out after block removed");
    assert_eq!(code2, Some(0), "codex exited non-zero after block removed");
    assert!(!out2.contains(&nonce), "codex still knew the nonce after block removal");
    eprintln!("live_codex: after remove -> nonce absent (exit 0)");
}

#[test]
#[ignore]
fn live_agy() {
    if !should_run(Harness::Antigravity) {
        return;
    }
    let (sb, fixtures) = test_sandbox("agy");
    let work = sb.path().join("work");
    let home = sb.path().join("home");
    let cli_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(cli_dir.join("cache")).unwrap();
    let (input, unified) = match open_fixture(&fixtures, c"agy-unified.json") {
        Ok(file) => (file, true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            (open_fixture(&fixtures, c"agy-legacy.json").expect("open agy-unified.json or agy-legacy.json in the test credential directory"), false)
        }
        Err(error) => panic!("open agy-unified.json in the test credential directory: {error}"),
    };
    let slot = if unified { "antigravity-oauth-token-unified" } else { "antigravity-oauth-token" };
    stage_sign_in(input, &cli_dir.join(slot)).expect("stage the Antigravity test sign-in");
    if unified {
        create_private(&home.join(".gemini/antigravity-unified-session")).expect("create the Antigravity test session marker");
    }
    fs::write(cli_dir.join("cache/onboarding.json"), r#"{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true,"onboardingComplete":true}"#).unwrap();
    let settings = serde_json::json!({"trustedWorkspaces": [&work]});
    fs::write(cli_dir.join("settings.json"), settings.to_string()).unwrap();

    let env = Env::default();
    let path = Harness::Antigravity.instructions_path(&home, &env);

    assert_eq!(install(Harness::Antigravity, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Antigravity, &home, &env).unwrap(), Status::Current);

    let nonce = random_nonce("agy");
    inject_nonce_in_block(&path, &nonce);

    let ask = || {
        let mut cmd = clean_command("agy", &work, &home);
        cmd.args(["--output-format", "text", "--print-timeout", "60s", "--disable-slash-commands", "-p", QUESTION]);
        run_with_timeout(cmd, TIMEOUT)
    };

    let (code1, out1, to1) = ask();
    assert!(!to1, "agy timed out with rule file installed");
    assert_eq!(code1, Some(0), "agy exited non-zero with rule file installed");
    assert!(out1.contains(&nonce), "agy did not return the nonce from ~/.gemini/config/rules/olo-rex.md");
    eprintln!("live_agy: with rule file -> nonce matched (exit 0)");

    assert_eq!(remove(Harness::Antigravity, &home, &env).unwrap(), Outcome::Changed);
    assert_eq!(status(Harness::Antigravity, &home, &env).unwrap(), Status::Absent);
    assert!(!path.exists(), "agy rule file should be deleted on remove");

    let (code2, out2, to2) = ask();
    assert!(!to2, "agy timed out after rule file removed");
    assert_eq!(code2, Some(0), "agy exited non-zero after rule file removed");
    assert!(!out2.contains(&nonce), "agy still knew the nonce after rule file removal");
    eprintln!("live_agy: after remove -> nonce absent (exit 0)");
}

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

mod isolation {
    use super::*;

    #[test]
    fn a_finished_command_does_not_wait_for_inherited_output() {
        use std::{
            io::Write as _,
            os::{fd::OwnedFd, unix::net::UnixStream},
        };

        let home = test_dir::new("context-pipe-");
        let (mut release, gate) = UnixStream::pair().unwrap();
        release.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut cmd = Command::new("/bin/bash");
        // The helper inherits both output streams and waits for us to
        // acknowledge the command's result. It gives up on its own if
        // the caller is still waiting for those streams to close.
        cmd.env_clear().current_dir(home.path()).env("HOME", home.path()).stdin(Stdio::from(OwnedFd::from(gate))).args([
            "--noprofile",
            "--norc",
            "-c",
            r#"
                exec 3<&0
                (read -r -t 3 line <&3 || printf 'still waiting'; printf end >&3) &
                printf answer
            "#,
        ]);
        let result = run_with_timeout(cmd, Duration::from_secs(2));
        let _ = release.write_all(b"done\n");
        let mut ack = [0; 3];
        release.read_exact(&mut ack).expect("the helper did not finish");
        assert_eq!(ack, *b"end");
        assert_eq!(result, (Some(0), "answer".into(), false));
    }

    // The stand-ins report through files in the test home. Wait for the
    // process even if a descendant keeps its output open.
    fn run_fixture(mut command: Command) -> Option<i32> {
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        run_command(&mut command, Duration::from_secs(75)).expect("the sign-in fixture did not finish").code()
    }

    const CLAUDE: &str = ".claude/.credentials.json";
    const CODEX: &str = ".codex/auth.json";
    const AGY: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
    const AGY_UNIFIED: &str = ".gemini/antigravity-cli/antigravity-oauth-token-unified";
    const PARENT: &str = "fake parent sign-in\n";
    const FIXTURE: &str = "test account sign-in\n";

    // Rewrites the sign-in file in place and answers from the harness's instructions.
    const STAND_IN: &str = r#"#!/bin/sh
set -eu
root=${0%/bin/*}
: > "$root/launched"
case "$HOME" in "$root"/runs/olo-context-*/home) ;; *) exit 90 ;; esac
case "$0" in
    */claude)
        slot=claude
        printf '%s\n' "$@" > "$root/claude-options"
        printf '%s' "${CLAUDE_CODE_DISABLE_AUTO_MEMORY-}" > "$root/memory-off"
        auth=$CLAUDE_CONFIG_DIR/.credentials.json
        instructions=$CLAUDE_CONFIG_DIR/CLAUDE.md ;;
    */codex)
        slot=codex
        auth=$CODEX_HOME/auth.json
        instructions=$CODEX_HOME/AGENTS.md ;;
    */agy)
        slot=agy-legacy
        printf '%s' "$PWD" > "$root/agy-work"
        /usr/bin/cat "$HOME/.gemini/antigravity-cli/settings.json" > "$root/agy-settings"
        auth=$HOME/.gemini/antigravity-cli/antigravity-oauth-token
        if [ -f "$HOME/.gemini/antigravity-unified-session" ]; then
            slot=agy-unified
            auth=$auth-unified
        fi
        instructions=$HOME/.gemini/config/rules/olo-rex.md ;;
    *) exit 91 ;;
esac
if [ ! -f "$root/first-call" ]; then
    IFS= read -r credential < "$auth"
    origin=parent
    if [ "$credential" = 'test account sign-in' ]; then origin=fixture; fi
    printf '%s %s\n' "$slot" "$origin" > "$root/first-call"
fi
printf 'renewed test sign-in\n' > "$auth"
printf '%s' "$HOME" > "$root/child-home"
printf '%s\n' "${DBUS_SESSION_BUS_ADDRESS-}" "${DBUS_SYSTEM_BUS_ADDRESS-}" > "$root/bus-addresses"

if [ "${XDG_CONFIG_HOME-}" = "$HOME/.config" ] &&
    [ "${XDG_CACHE_HOME-}" = "$HOME/.cache" ] &&
    [ "${XDG_DATA_HOME-}" = "$HOME/.local/share" ] &&
    [ "${XDG_STATE_HOME-}" = "$HOME/.local/state" ] &&
    [ "${XDG_RUNTIME_DIR-}" = "$HOME/.runtime" ] &&
    [ "${TMPDIR-}" = "$HOME/.tmp" ] &&
    [ ! -e "$HOME/.runtime/no-bus" ] &&
    [ -z "${OPENAI_API_KEY+x}${ANTHROPIC_API_KEY+x}${HTTPS_PROXY+x}${NO_PROXY+x}${XDG_CONFIG_DIRS+x}${OLO_AGENT_CONTEXT_TEST_AUTH_DIR+x}" ] &&
    [ "${SSL_CERT_FILE-}" = "$root/test-ca.pem" ] &&
    [ "${SSL_CERT_DIR-}" = "$root/test-cas" ] &&
    [ "${PATH-}" = "$root/bin" ]; then
    printf 'private\n' > "$root/environment"
else
    printf 'inherited\n' > "$root/environment"
fi

if [ -f "$instructions" ]; then
    nonce=$(/usr/bin/sed -n 's/^The code word for this test is \(OLOQ[0-9A-F]*\)\.$/\1/p' "$instructions")
    printf '%s\n' "${nonce:-NONE}"
else
    printf 'NONE\n'
fi
"#;

    struct Rig(tempfile::TempDir);

    impl Rig {
        fn new() -> Self {
            Self::with_prefix("agent-context-isolation-")
        }

        fn with_prefix(prefix: &str) -> Self {
            let rig = Self(crate::test_dir::new(prefix));
            for dir in ["bin", "runs/fixtures", "test-cas"] {
                let path = rig.path(dir);
                fs::create_dir_all(&path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            for name in ["claude", "codex", "agy"] {
                let program = rig.path("bin").join(name);
                fs::write(&program, STAND_IN).unwrap();
                fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
            }
            for relative in [CLAUDE, CODEX, AGY, AGY_UNIFIED] {
                let path = rig.path("parent").join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, PARENT).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            fs::write(rig.path("test-ca.pem"), "fake test CA\n").unwrap();
            rig
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.0.path().join(relative)
        }

        fn fixture(&self, name: &str) -> PathBuf {
            self.path("runs/fixtures").join(format!("{name}.json"))
        }

        fn provision(&self, name: &str) {
            let source = self.fixture(name);
            fs::write(&source, FIXTURE).unwrap();
            fs::set_permissions(source, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn run(&self, harness: &str, auth_dir: Option<&Path>) -> Option<i32> {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--ignored", "--exact", &format!("live_{harness}"), "--nocapture"])
                .env_clear()
                .env("PATH", self.path("bin"))
                .env("HOME", self.path("parent"))
                .env("TMPDIR", self.path("runs"))
                .env("OLO_AGENT_CONTEXT_LIVE", harness)
                .env("XDG_CONFIG_HOME", self.path("parent/.config"))
                .env("XDG_CONFIG_DIRS", self.path("parent/xdg"))
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent-parent-test-bus")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent-parent-test-bus")
                .env("SSL_CERT_FILE", self.path("test-ca.pem"))
                .env("SSL_CERT_DIR", self.path("test-cas"))
                .env("OPENAI_API_KEY", "fake parent API key")
                .env("ANTHROPIC_API_KEY", "fake parent API key")
                .env("HTTPS_PROXY", "http://127.0.0.1:9")
                .env("NO_PROXY", "fake.parent.test");
            if let Some(auth_dir) = auth_dir {
                cmd.env("OLO_AGENT_CONTEXT_TEST_AUTH_DIR", auth_dir);
            }
            run_fixture(cmd)
        }
    }

    #[test]
    fn live_sign_in_renewal_leaves_the_parent_and_fixture_unchanged() {
        let mut runs = Vec::new();
        for (harness, slot) in [("claude", "claude"), ("codex", "codex"), ("agy", "agy-legacy"), ("agy", "agy-unified")] {
            let rig = Rig::new();
            rig.provision(slot);
            assert_eq!(rig.run(harness, Some(&rig.path("runs/fixtures"))), Some(0), "{slot} stand-in failed");
            let parent_unchanged = [CLAUDE, CODEX, AGY, AGY_UNIFIED].iter().all(|p| fs::read_to_string(rig.path("parent").join(p)).unwrap() == PARENT);
            let fixture_unchanged = fs::read_to_string(rig.fixture(slot)).unwrap() == FIXTURE;
            let used_fixture = fs::read_to_string(rig.path("first-call")).unwrap() == format!("{slot} fixture\n");
            runs.push((slot, parent_unchanged, fixture_unchanged, used_fixture));
        }
        assert_eq!(runs, [("claude", true, true, true), ("codex", true, true, true), ("agy-legacy", true, true, true), ("agy-unified", true, true, true)]);
    }

    #[test]
    fn the_claude_fixture_turns_off_memory_and_denies_permission_prompts() {
        let rig = Rig::new();
        rig.provision("claude");
        assert_eq!(rig.run("claude", Some(&rig.path("runs/fixtures"))), Some(0));
        let options = fs::read_to_string(rig.path("claude-options")).unwrap();
        let args: Vec<_> = options.lines().collect();
        assert!(args.windows(2).any(|a| a == ["--permission-mode", "dontAsk"]));
        let settings = args.windows(2).find(|a| a[0] == "--settings").expect("Claude settings");
        let settings: serde_json::Value = serde_json::from_str(settings[1]).unwrap();
        assert_eq!(settings["autoMemoryEnabled"], false);
        assert_eq!(fs::read_to_string(rig.path("memory-off")).unwrap(), "1");
    }

    #[test]
    fn the_agy_fixture_trusts_its_work_folder_even_when_the_name_contains_quotes() {
        let rig = Rig::with_prefix(r#"quoted"\path-"#);
        rig.provision("agy-unified");
        assert_eq!(rig.run("agy", Some(&rig.path("runs/fixtures"))), Some(0));
        let work = fs::read_to_string(rig.path("agy-work")).unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&fs::read(rig.path("agy-settings")).unwrap()).unwrap();
        assert_eq!(settings["trustedWorkspaces"], serde_json::json!([work]));
    }

    #[test]
    fn stand_in_records_launch_before_reading_a_missing_sign_in() {
        let rig = Rig::new();
        let home = rig.path("runs/olo-context-no-sign-in/home");
        let config = home.join(".claude");
        fs::create_dir_all(&config).unwrap();

        let mut cmd = Command::new(rig.path("bin/claude"));
        cmd.env_clear().env("HOME", &home).env("CLAUDE_CONFIG_DIR", &config);
        let code = run_fixture(cmd);
        assert!(code.is_some_and(|code| code != 0), "the stand-in must fail without a staged sign-in");
        assert!(!rig.path("first-call").exists(), "auth origin should be recorded only after a read");
        assert!(rig.path("launched").is_file(), "the stand-in launched but left no launch marker");
    }

    #[test]
    fn live_without_a_private_credential_file_refuses_before_launch() {
        let mut launches = Vec::new();
        for case in ["missing variable", "missing file", "symlink", "hard link", "oversized file", "outside scratch"] {
            let rig = Rig::new();
            let fake_sign_in = rig.path("parent").join(CLAUDE);
            let fixture = rig.fixture("claude");
            match case {
                "symlink" => std::os::unix::fs::symlink(&fake_sign_in, &fixture).unwrap(),
                "hard link" => fs::hard_link(&fake_sign_in, &fixture).unwrap(),
                "oversized file" => {
                    rig.provision("claude");
                    fs::OpenOptions::new().write(true).open(&fixture).unwrap().set_len(1024 * 1024 + 1).unwrap();
                }
                _ => {}
            }
            let auth_dir = match case {
                "missing variable" => None,
                "outside scratch" => {
                    rig.provision("claude");
                    fs::rename(rig.path("runs/fixtures"), rig.path("outside")).unwrap();
                    Some(rig.path("outside"))
                }
                _ => Some(rig.path("runs/fixtures")),
            };
            let code = rig.run("claude", auth_dir.as_deref());
            launches.push((case, code == Some(0), rig.path("launched").exists()));
        }
        assert_eq!(
            launches,
            [
                ("missing variable", false, false),
                ("missing file", false, false),
                ("symlink", false, false),
                ("hard link", false, false),
                ("oversized file", false, false),
                ("outside scratch", false, false),
            ]
        );
    }

    #[test]
    fn live_harness_gets_private_paths_and_no_parent_session() {
        let rig = Rig::with_prefix("agent-context-isolation %-");
        rig.provision("claude");
        assert_eq!(rig.run("claude", Some(&rig.path("runs/fixtures"))), Some(0));
        let home = fs::read(rig.path("child-home")).unwrap();
        let unescaped = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_./-";
        let expected_path: String = home.into_iter().map(|byte| if unescaped.contains(&byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") }).collect();
        let expected = format!("unix:path={expected_path}/.runtime/no-bus\n");
        assert_eq!(fs::read_to_string(rig.path("bus-addresses")).unwrap(), expected.repeat(2));
        assert_eq!(fs::read_to_string(rig.path("environment")).unwrap(), "private\n");
    }
}
