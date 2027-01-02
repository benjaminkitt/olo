//! A private peer answers the test binary's wire requests. No provider runs.
use olo_armada_proto::{
    AgyLoginSession, CliKind, Request, ResponseData, RpcEnvelope, RpcReply, ServerPush,
    account_login::{self as login, Kind},
    presence::{PRESENT_HEADER, Presenting},
    provider_accounts::{Command as Ask, REVISION, Snapshot},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    process::{Command, Output},
    time::Duration,
};

#[path = "../src/test_dir.rs"]
mod test_dir;

fn fixture() -> Snapshot {
    serde_json::from_value(json!({"revision": REVISION, "programs":[{
        "cli":"codex","mode":"account_pool","phase":"blocked","generation":4,"change_id":"attempt4",
        "counts":{"projects":1,"runs":0,"jobs":0,"pending":0,"paused":1,"missing":0,"stopped":1,"saved":1},
        "next_account":"sam","wake":1800000060000_i64,"expected_reset":1800000000000_i64,
        "reason":"waiting_for_quota","fault":false,"actions":["add","change","retry"],
        "accounts":[{"id":"sam","label":"Sam","active":false,"disabled":false,"sign_in":3,"revision":4,
            "eligibility":"limited","reading":"last_session","windows":[{
                "bucket":"codex","period":"week","remaining":1.01,"source":"rollout","observed":1799999500000_i64,"reset":1800000000000_i64
            }]}]
    }]}))
    .unwrap()
}

fn run(args: &[&str], terminal: Option<File>, mut answer: impl FnMut(&str, UnixStream) + Send) -> Output {
    run_with_child(args, terminal, move |_, line, stream| answer(line, stream))
}

fn run_with_child(args: &[&str], terminal: Option<File>, mut answer: impl FnMut(u32, &str, UnixStream) + Send) -> Output {
    use std::process::Stdio;
    let dir = test_dir::TestDir::new("providers");
    use std::os::unix::ffi::OsStrExt as _;
    // oa must use the socket the agent inherited, even outside UTF-8.
    let sock = dir.join(std::ffi::OsStr::from_bytes(b"peer-\xff"));
    let listener = UnixListener::bind(&sock).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oa"));
    cmd.env_clear()
        .env("HOME", &*dir)
        .env("TMPDIR", &*dir)
        .env("OLO_ARMADA_SOCK", &sock)
        .env("OLO_ARMADA_STATE_DIR", &*dir)
        .env("XDG_RUNTIME_DIR", &*dir)
        .env("USER", "sue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("provider")
        .args(args);
    if let Some(tty) = terminal {
        cmd.stdin(tty.try_clone().unwrap()).stderr(tty);
    }
    std::thread::scope(|s| {
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let peer = s.spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let mut line = String::new();
                // Read exactly the line. A login frame can already follow it.
                BufReader::with_capacity(1, &stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    break;
                }
                answer(pid, line.trim_end(), stream);
            }
        });
        let out = child.wait_with_output().unwrap();
        let _ = UnixStream::connect(sock);
        peer.join().unwrap();
        out
    })
}

fn rpc(line: &str, mut socket: UnixStream, answer: impl FnOnce(Request) -> RpcReply) {
    let env: RpcEnvelope = serde_json::from_str(line).unwrap();
    let mut reply = answer(env.request);
    reply.id = env.id;
    writeln!(socket, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
}

#[test]
fn pi_host_list_distinguishes_missing_credentials_from_unrecognised_settings() {
    for (detail, expected) in [(None, "/login"), (Some("Check Pi settings"), "Check Pi settings")] {
        let out = run(&["list"], None, |line, socket| {
            rpc(line, socket, |req| match req {
                Request::ProviderList => RpcReply::ok(1, ResponseData::Providers(serde_json::from_value(json!([{
                    "cli":"pi","display_name":"Pi","supports_pool":false,"use_token_pool":false,
                    "cli_available":true,"direct_signed_in":false,"direct_detail":detail
                }])).unwrap())),
                Request::ProviderAccounts(_) => RpcReply::err(1, "invalid_json", "older build"),
                _ => panic!("unexpected request"),
            });
        });
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.success() && said.contains(expected), "{said}");
        assert_eq!(said.contains("account=not signed in"), detail.is_none());
    }
}

#[test]
fn provider_list_keeps_pi_and_reports_the_account_wake_only_when_supported() {
    for supported in [true, false] {
        let result = run(&["list", "--json"], None, |line, socket| {
            rpc(line, socket, |req| match req {
                Request::ProviderList => RpcReply::ok(
                    1,
                    ResponseData::Providers(
                        serde_json::from_value(json!([{
                            "cli":"pi","display_name":"Pi","supports_pool":true,"use_token_pool":false,
                            "cli_available":true,"direct_signed_in":false
                        }]))
                        .unwrap(),
                    ),
                ),
                Request::ProviderAccounts(Ask::List { revision: REVISION }) if supported => RpcReply::ok(1, ResponseData::ProviderAccounts(fixture())),
                Request::ProviderAccounts(_) => RpcReply::err(1, "invalid_json", "older build"),
                _ => panic!("list asked to change something"),
            });
        });
        assert!(result.status.success());
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["data"]["data"][0]["cli"], "pi");
        if supported {
            let program = &value["account_pool"]["programs"][0];
            assert_eq!(program["wake"], 1800000060000_i64);
            assert_eq!(program["accounts"][0]["windows"][0]["remaining"], 1.01);
            assert_eq!(program["accounts"][0]["reading"], "last_session");
        } else {
            assert!(value.get("account_pool").is_none());
        }
    }
}

/// Set Up waits for `oa provider inspect-programs`. A program whose version the daemon gives
/// (it does only for the file it checked) is named without another check; the others are all
/// asked for at once (this peer answers none before it has every asking), and one that can't
/// be verified takes no other's name with it.
#[test]
fn programs_are_inspected_at_once_and_those_already_checked_are_not_asked_again() {
    use olo_armada_proto::programs::{self, Action, Editor, Settings, Status, Target};
    let program = |cli: CliKind, installed: bool, version: Option<&str>| Status {
        target: Target { host: "h".into(), user: "sue".into(), cli, recipe: programs::REVISION, revision: 0, installed: installed.then(|| "/home/sue/p:1:2:3:4".into()) },
        detected: None,
        custom: false,
        checked: version.is_some(),
        owned: false,
        version: version.map(str::to_owned),
        issue: None,
        operation: None,
    };
    let rows: Vec<Value> = [program(CliKind::Codex, true, Some("1.0")), program(CliKind::Claude, true, None), program(CliKind::Antigravity, false, None), program(CliKind::Pi, true, None)]
        .map(|status| json!({"cli": status.target.cli, "display_name": "", "supports_pool": false, "use_token_pool": false, "cli_available": true, "direct_signed_in": false, "program": status}))
        .into();
    let mut waiting = Vec::new();
    let out = run(&["inspect-programs"], None, |line, socket| {
        let env: RpcEnvelope = serde_json::from_str(line).unwrap();
        match env.request {
            Request::ProviderList => rpc(line, socket, |_| RpcReply::ok(1, ResponseData::Providers(serde_json::from_value(json!(rows)).unwrap()))),
            Request::AgentProgram(asked) if matches!(asked.action, Action::Read) => {
                waiting.push((line.to_owned(), socket, asked.target.cli));
                if waiting.len() == 2 {
                    for (line, socket, cli) in waiting.drain(..) {
                        rpc(&line, socket, |_| match cli {
                            CliKind::Claude => RpcReply::ok(1, ResponseData::AgentProgram(Box::new(Editor { status: program(cli, true, Some("2.0")), settings: Settings::default() }))),
                            CliKind::Pi => RpcReply::err(1, "changed", "The program changed."),
                            _ => panic!("{cli:?} was checked again"),
                        });
                    }
                }
            }
            _ => panic!("inspecting asked to change something"),
        }
    });
    let mut named: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    named.sort_unstable();
    assert_eq!((named, out.status.success()), (vec!["claude", "codex"], false));
}

#[test]
fn a_preview_cannot_double_as_consent_or_retry_a_different_change() {
    for (args, action) in [
        (&["mode", "codex", "account_pool"][..], "mode"),
        (&["account", "change", "codex", "sam"], "change"),
        (&["account", "stop-now", "codex"], "stop_now"),
        (&["confirm", "codex", "shown"], "confirm"),
        (&["mode", "codex", "--clear-pin", "shown", "p/kim"], "clear_pin"),
        (&["account", "retry", "codex"], "retry"),
    ] {
        let mut requests = Vec::new();
        let out = run(args, None, |line, sock| {
            rpc(line, sock, |req| {
                let Request::ProviderAccounts(command) = req else { panic!("used a legacy command") };
                if matches!(command, Ask::List { .. }) {
                    return RpcReply::ok(1, ResponseData::ProviderAccounts(fixture()));
                }
                let request = serde_json::to_value(command).unwrap();
                requests.push(request.clone());
                if matches!(action, "mode" | "change" | "stop_now") {
                    RpcReply::ok(
                        1,
                        ResponseData::ProviderPreview(
                            serde_json::from_value(json!({
                                "revision":REVISION,"cli":"codex","action":action,"operation":"shown","generation":4,
                                "target":request["target"],"next_account":request["account"],"missing":2,
                                "affected":[{"tree":"p","handle":"kim","jobs":["build"],"running":true,"conflicts":[]}]
                            }))
                            .unwrap(),
                        ),
                    )
                } else {
                    RpcReply::ok(1, ResponseData::Ok)
                }
            })
        });
        assert!(out.status.success());
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request["action"], action);
        let text = String::from_utf8(out.stdout).unwrap();
        match action {
            "retry" => assert_eq!(request["operation"], "attempt4"),
            "clear_pin" => assert_eq!((&request["operation"], &request["tree"], &request["handle"]), (&json!("shown"), &json!("p"), &json!("kim"))),
            "confirm" => assert!(request["operation"] == "shown" && request["consent"] == true),
            _ => {
                assert!(text.contains("p/kim") && text.contains("build") && text.contains("shown"));
                if action == "stop_now" {
                    assert!(text.contains("2 missing"))
                }
            }
        }
    }
    let stale = run(&["account", "change", "codex", "sam", "--json"], None, |line, sock| {
        rpc(line, sock, |_| {
            RpcReply::ok(
                1,
                ResponseData::ProviderPreview(
                    serde_json::from_value(json!({
                        "revision":REVISION,"cli":"codex","action":"change","operation":"other","generation":4,
                        "next_account":"kim","affected":[],"missing":0
                    }))
                    .unwrap(),
                ),
            )
        })
    });
    assert!(!stale.status.success(), "oa offered approval for a different account");
    assert!(!String::from_utf8(stale.stdout).unwrap().contains("other"));
    let denied = run(&["account", "change", "codex", "sam", "--json"], None, |line, sock| rpc(line, sock, |_| RpcReply::err(1, "denied", "private peer details")));
    assert!(!denied.status.success());
    let reply: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(reply["error_code"], "denied");
    assert!(!reply.to_string().contains("private peer details"));
}

// Drive a private terminal by its prompts, independently of the JSON pipe.
fn answer_prompt(master: &mut File, prompt: &str, answer: &[u8]) {
    let mut seen = Vec::new();
    while !seen.ends_with(prompt.as_bytes()) {
        let mut fd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: fd is one live poll descriptor.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 30_000) }, 1, "missing prompt {prompt}");
        let mut byte = [0];
        master.read_exact(&mut byte).unwrap();
        seen.push(byte[0]);
        assert!(seen.len() < 4096);
    }
    assert!(!seen.windows(login::KEY_BYTES).any(|b| b == [b'K'; login::KEY_BYTES]));
    master.write_all(answer).unwrap();
}

#[test]
fn adding_an_account_keeps_the_terminal_out_of_json_and_reattaches_before_saving() {
    for (outcome, said) in [(Some(Kind::Added), "added"), (Some(Kind::Replaced), "replaced"), (None, "cancelled")] {
        let cancel = outcome.is_none();
        let size = libc::winsize { ws_col: 80, ws_row: 24, ws_xpixel: 0, ws_ypixel: 0 };
        let (master, slave) = olo_pty::open(&size).unwrap();
        let mut master = File::from(master);
        let mut presence = None;
        let mut connections = 0;
        let out = run(&["account", "add", "codex", "--json"], Some(File::from(slave)), |line, mut sock| {
            if line.starts_with('{') {
                return rpc(line, sock, |req| {
                    assert!(matches!(req, Request::ProviderAccounts(Ask::List { revision: REVISION })));
                    RpcReply::ok(1, ResponseData::ProviderAccounts(fixture()))
                });
            }
            let (channel, header) = line.split_once(' ').unwrap();
            if channel == PRESENT_HEADER {
                let p: Presenting = serde_json::from_str(header).unwrap();
                assert!(p.scoped_pty && p.ports.version == olo_armada_proto::ports::VERSION);
                assert_eq!(p.user.unwrap().handle, "sue");
                let ticket = ServerPush::Ports { ticket: "fictional-ticket".into(), forwards: vec![] };
                writeln!(sock, "{}", serde_json::to_string(&ticket).unwrap()).unwrap();
                presence = Some(sock);
                return;
            }
            assert_eq!(channel, login::HEADER);
            let login: login::Open = serde_json::from_str(header).unwrap();
            assert!(presence.is_some() && login.ticket == "fictional-ticket" && login.user.handle == "sue" && login.program == CliKind::Codex);
            connections += 1;
            let (action, key) = Kind::read(&sock).unwrap();
            if connections == 1 {
                assert_eq!(action, Kind::Start);
            } else {
                assert_eq!(action, Kind::Attach);
                assert!(key[..] == [b'K'; login::KEY_BYTES]);
            }
            Kind::Key.send(&sock, &[b'K'; login::KEY_BYTES]).unwrap();
            assert_eq!(Kind::read(&sock).unwrap().0, Kind::Size);
            if cancel {
                Kind::Output.send(&sock, b"cancel here").unwrap();
                answer_prompt(&mut master, "cancel here", &[0x1d]);
                assert_eq!(Kind::read(&sock).unwrap().0, Kind::Cancel);
                Kind::NoAccount.send(&sock, &[]).unwrap();
                return;
            }
            if connections == 1 {
                drop(sock);
                answer_prompt(&mut master, "Reattach? [y/N] ", b"y");
                return;
            }
            Kind::Output.send(&sock, b"fictional output").unwrap();
            answer_prompt(&mut master, "fictional output", b"z");
            let (kind, bytes) = Kind::read(&sock).unwrap();
            assert!(kind == Kind::Input && bytes[..] == *b"z");
            for (kind, prompt, response) in [
                (Kind::Exited, "Close and save? [y/N] ", Kind::Close),
                (Kind::SaveFailed, "Retry save? [y/N] ", Kind::Retry),
                (Kind::Standby, "Replace the saved standby sign-in? [y/N] ", Kind::Confirm),
                (Kind::Renew, "Replace the active account’s saved sign-in? [y/N] ", Kind::Confirm),
            ] {
                kind.send(&sock, &[]).unwrap();
                answer_prompt(&mut master, prompt, b"y");
                assert_eq!(Kind::read(&sock).unwrap().0, response);
            }
            outcome.unwrap().send(&sock, &[]).unwrap();
        });
        assert_eq!(out.status.success(), !cancel);
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        if cancel {
            assert_eq!(connections, 1);
            assert_eq!(result["error_code"], said);
        } else {
            assert_eq!(connections, 2);
            assert_eq!(result, json!({"ok":true,"result":said}));
        }
        assert!(out.stderr.is_empty());
    }
    let denied = run(&["account", "add", "codex", "--json"], None, |_, _| panic!("attempted login without a terminal"));
    assert!(!denied.status.success());
}

/// A sign-in that adds no account says why, in the question to try again and in the final
/// answer. The daemon can be from an earlier or a later release. (Fault: every refusal read
/// “No account added.”)
#[test]
fn an_account_that_was_not_added_says_why() {
    // The sign-in version the daemon advertises, whether the program ran, the reason as it
    // goes on the wire, and what `oa` says.
    let cases: [(Option<u8>, bool, &[u8], &str); 5] = [
        (None, true, &[], "No account added."),
        (Some(3), false, &[5], "No account added. Another change to this program’s accounts is in progress."),
        (Some(3), true, &[7], "No account added. Account Pool found no sign-in to save. If the program said it signed in, update Olo on this host."),
        (Some(4), true, &[200], "No account added."),
        (Some(3), true, &[14], "Account Pool stopped answering and may have saved the account. Check oa provider list before trying again."),
    ];
    for (advertised, ran, reason, said) in cases {
        // (The pool may have saved this one, so `oa` doesn't ask to sign in again.)
        let unsure = reason == [14];
        let size = libc::winsize { ws_col: 80, ws_row: 24, ws_xpixel: 0, ws_ypixel: 0 };
        let (master, slave) = olo_pty::open(&size).unwrap();
        let mut master = Some(File::from(master));
        let mut presence = None;
        // (The closure owns the terminal's other end, so a failed check in it ends `oa` too.)
        let out = run(&["account", "add", "codex", "--json"], Some(File::from(slave)), move |line, mut sock| {
            if line.starts_with('{') {
                let listing = Snapshot { login_version: advertised, ..fixture() };
                return rpc(line, sock, |_| RpcReply::ok(1, ResponseData::ProviderAccounts(listing)));
            }
            let (channel, header) = line.split_once(' ').unwrap();
            if channel == PRESENT_HEADER {
                let ticket = ServerPush::Ports { ticket: "fictional-ticket".into(), forwards: vec![] };
                writeln!(sock, "{}", serde_json::to_string(&ticket).unwrap()).unwrap();
                presence = Some(sock);
                return;
            }
            let open: login::Open = serde_json::from_str(header).unwrap();
            assert!(presence.is_some());
            assert_eq!(open.version, if advertised.is_some() { 3 } else { 1 });
            assert_eq!(Kind::read(&sock).unwrap().0, Kind::Start);
            let tty = master.as_mut().unwrap();
            if ran {
                Kind::Key.send(&sock, &[b'K'; login::KEY_BYTES]).unwrap();
                assert_eq!(Kind::read(&sock).unwrap().0, Kind::Size);
                Kind::Exited.send(&sock, &[]).unwrap();
                answer_prompt(tty, "Close and save? [y/N] ", b"y");
                assert_eq!(Kind::read(&sock).unwrap().0, Kind::Close);
            }
            Kind::NoAccount.send(&sock, reason).unwrap();
            if unsure {
                // A question would find its terminal gone.
                master = None;
            } else {
                answer_prompt(tty, &format!("{said} Try again? [y/N] "), b"n");
            }
        });
        assert_eq!(out.status.code(), Some(1));
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        let code = if unsure { "unverified" } else { "no_account" };
        assert_eq!((&result["error_code"], &result["error"]), (&json!(code), &json!(said)), "told {reason:?}");
    }
}

/// A sign-in that installed its account with a warning says it signed in on stdout and the
/// warning on stderr, and exits 0: the account is in use. (Fault: the warning reached
/// nobody, so a sign-in file left behind went unknown, 2026-12-18 review.)
#[test]
fn a_sign_in_with_a_warning_says_it_on_stderr_and_succeeds() {
    let warning = "The new account is in use, though the folder could not be synced to disk: Input/output error (os error 5). The sign-in could be lost if the host loses power before the disk writes it.";
    let out = run(&["login", "agy"], None, |line, socket| {
        rpc(line, socket, |req| match req {
            Request::ProviderLoginStart { cli: CliKind::Antigravity } => RpcReply::ok(
                1,
                ResponseData::AgyLoginSession(
                    serde_json::from_value(json!({"login_id": "l1", "cli": "antigravity", "state": "completed", "email": "new@example.com", "detail": "Signed in to Antigravity as new@example.com.", "warning": warning})).unwrap(),
                ),
            ),
            other => panic!("unexpected request {other:?}"),
        });
    });
    let (said, warned) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap());
    assert!(out.status.success(), "{said}{warned}");
    assert_eq!(said, "Signed in as new@example.com.\n");
    assert_eq!(warned, format!("warning: {warning}\n"));
}

/// An empty line at the code prompt cancels, and the cancel's answer says how the sign-in
/// ended. The provider can finish while the prompt waits, so a sign-in that completed reads
/// as signed in, with its warning, and a cancel the host refused says nothing of the
/// account. (Fault: `oa` dropped the answer and always said “Cancelled. Existing account
/// unchanged.”, 2026-12-18 review.)
#[test]
fn an_empty_code_line_reports_how_the_sign_in_ended() {
    let warning = "The new account is in use, though the folder could not be synced to disk: Input/output error (os error 5). The sign-in could be lost if the host loses power before the disk writes it.";
    let session = |state: &str| -> AgyLoginSession {
        serde_json::from_value(json!({"login_id": "l1", "cli": "claude", "state": state, "auth_url": "https://claude.invalid/sign-in", "email": "new@example.com", "warning": (state == "completed").then_some(warning)})).unwrap()
    };
    for (answer, code, out, err) in [
        ("completed", 0, "Signed in as new@example.com.", format!("warning: {warning}\n")),
        ("cancelled", 1, "Canceled. Existing account unchanged.", String::new()),
        ("refused", 1, "", "error: unknown provider login session ID\n".to_owned()),
    ] {
        let ran = run(&["login", "claude"], None, |line, socket| {
            rpc(line, socket, |req| match req {
                Request::ProviderLoginStart { cli: CliKind::Claude } => RpcReply::ok(1, ResponseData::AgyLoginSession(session("awaiting_code"))),
                Request::AgyLoginCancel { login_id } if login_id == "l1" && answer == "refused" => RpcReply::err(1, "not_found", "unknown provider login session ID"),
                Request::AgyLoginCancel { login_id } if login_id == "l1" => RpcReply::ok(1, ResponseData::AgyLoginSession(session(answer))),
                other => panic!("unexpected request {other:?}"),
            });
        });
        let (said, warned) = (String::from_utf8(ran.stdout).unwrap(), String::from_utf8(ran.stderr).unwrap());
        assert_eq!(ran.status.code(), Some(code), "{answer}: {said}{warned}");
        let said = said.rsplit_once("(empty to cancel): ").map_or(said.as_str(), |(_, after)| after);
        assert!(said.starts_with(out) && (answer == "cancelled" || !said.contains("unchanged")), "{answer}: {said}");
        assert_eq!(warned, err, "{answer}");
    }
}

#[test]
fn provider_login_reports_only_restarts_the_daemon_scheduled() {
    for count in [0, 2] {
        let out = run(&["login", "claude"], None, |line, socket| {
            rpc(line, socket, |req| {
                assert!(matches!(req, Request::ProviderLoginStart { cli: CliKind::Claude }));
                let session = json!({"login_id":"l1", "cli":"claude", "state":"completed", "email":"new@example.com", "restarting_agents":count});
                RpcReply::ok(1, ResponseData::AgyLoginSession(serde_json::from_value(session).unwrap()))
            });
        });
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.success() && said.contains("Signed in as new@example.com."), "{said}");
        assert!(said.contains(if count == 0 { "No agents" } else { "2 agents" }), "{said}");
    }
}

#[test]
fn provider_login_cancels_abandoned_codes_and_notices_browser_completion() {
    use std::os::fd::OwnedFd;
    let mut results = Vec::new();
    for case in ["interrupt", "control", "refused", "browser"] {
        let (input, mut writer) = UnixStream::pair().unwrap();
        // A reader waiting for a code after the browser finished must still let the test end.
        input.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        match case {
            "control" => writer.write_all(b"fake\x01code\n").unwrap(),
            "refused" => writer.write_all(b"old-code\n").unwrap(),
            _ => {}
        }
        let (mut submits, mut cancels) = (0, 0);
        let out = run_with_child(&["login", "claude"], Some(File::from(OwnedFd::from(input))), |pid, line, socket| {
            let mut started = false;
            rpc(line, socket, |req| {
                let (state, error) = match req {
                    Request::ProviderLoginStart { cli: CliKind::Claude } => {
                        started = true;
                        ("awaiting_code", None)
                    }
                    Request::AgyLoginSubmitCode { login_id, .. } if login_id == "l1" => {
                        submits += 1;
                        ("awaiting_code", Some("Try a fresh code."))
                    }
                    Request::AgyLoginPoll { login_id } if login_id == "l1" && case == "browser" => ("completed", None),
                    Request::AgyLoginCancel { login_id } if login_id == "l1" => {
                        cancels += 1;
                        ("cancelled", None)
                    }
                    _ => panic!("unexpected request for {case}"),
                };
                let session = json!({"login_id":"l1", "cli":"claude", "state":state, "auth_url":"https://claude.invalid/sign-in", "error":error});
                RpcReply::ok(1, ResponseData::AgyLoginSession(serde_json::from_value(session).unwrap()))
            });
            if case == "interrupt" && started {
                // SAFETY: this is the test's own child, waiting for a code on our open stream.
                assert_eq!(unsafe { libc::kill(pid.try_into().unwrap(), libc::SIGINT) }, 0);
            }
        });
        results.push((case, out.status.code(), submits, cancels));
    }
    assert_eq!(results, [("interrupt", Some(1), 0, 1), ("control", Some(1), 0, 1), ("refused", Some(1), 1, 1), ("browser", Some(0), 0, 0)]);
}
