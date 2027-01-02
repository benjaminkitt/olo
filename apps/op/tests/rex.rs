//! Run the installed pair of command names in a private Rex session.
//! Both Passwords and the desktop reply with dummy values.

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use olo_keychain::{CliQuery, Request, Response};
use olo_rex_client::{ControlClient, ControlEvent, KeymapAction, desktop::ENTRY};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
    time::timeout,
};

#[path = "../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;
use scratch::{Events, Result, Scratch};

const LOCAL: &str = "op://work/host/key";
const FILE: &str = "op://work/host/file";
const INCOMPLETE: &str = "op://work/host/incomplete";
const REMOTE: &str = "op://work/desktop/key";

enum Desktop<'a> {
    Inject(&'a [String]),
    Reply(Value, Value),
    Transfer(std::collections::VecDeque<(&'static str, Value, Value)>),
}

struct Shell {
    server: Scratch,
    passwords: UnixListener,
    desktop: ControlClient,
    events: Events,
    session: String,
    block: String,
    settings: Vec<(&'static str, String)>,
}

impl Shell {
    async fn start() -> Result<Option<Self>> {
        let Some(server) = Scratch::start().await? else { return Ok(None) };
        let passwords = UnixListener::bind(server.dir.join("k.sock"))?;
        symlink(env!("CARGO_BIN_EXE_olo-op"), server.dir.join("op"))?;
        let (desktop, events) = server.connect().await?;
        let (session, _, block) = server.session(&desktop, "op").await?;
        Self::attach(&desktop, &session, None).await?;
        Ok(Some(Self { server, passwords, desktop, events, session, block, settings: Vec::new() }))
    }

    /// `words` says which desktop the client is of. An older one doesn't say.
    async fn attach(desktop: &ControlClient, session: &str, words: Option<&str>) -> Result {
        let action = |name: &str| KeymapAction { kind: Some("client".into()), name: name.into(), args: Some(json!({"type": "object"})), ..Default::default() };
        let mut actions = Vec::from(["olo.op", "olo.wait", "olo.file"].map(action));
        actions.extend(words.map(|words| KeymapAction { args: None, keywords: Some(words.into()), ..action(ENTRY) }));
        desktop.client_keymap(&actions, &[], &[]).await?;
        desktop.session_attach(session).await?;
        Ok(())
    }

    /// Check the whole request, including the encoded input. A private
    /// template or a host value must never reach the desktop.
    async fn run(&mut self, argv: &[&str], input: &str, local_error: Option<Response>, mut exchange: Option<Desktop<'_>>) -> Result<Output> {
        let dir = &self.server.dir;
        let program = if argv[0] == "op" { dir.join("op") } else { env!("CARGO_BIN_EXE_olo-op").into() };
        let mut child = Command::new(program)
            .args(&argv[1..])
            .env_clear()
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("OLO_KEYCHAIN_SOCKET", dir.join("k.sock"))
            .env("REX_SERVER_SOCKET", &self.server.sock)
            .env("REX_BLOCK", &self.block)
            .env("OP_DEV_VAULT", "work")
            .envs(self.settings.iter().map(|(k, v)| (*k, v)))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes()).await?;
        let finished = child.wait_with_output();
        tokio::pin!(finished);
        let mut asked = false;
        loop {
            tokio::select! {
                pair = self.passwords.accept() => {
                    let (mut stream, _) = pair?;
                    let mut line = String::new();
                    BufReader::new(&mut stream).read_line(&mut line).await?;
                    let reply = match serde_json::from_str(&line)? {
                        Request::Cli { query: CliQuery::Resolve { ref references, local_first } } => {
                            assert!(!asked, "repeated local request");
                            asked = true;
                            local_error.clone().unwrap_or_else(|| {
                                let values = references.iter().map(|r| match r.as_str() {
                                    LOCAL => json!("host-only"),
                                    FILE | INCOMPLETE => json!({"attachment": true}),
                                    _ => Value::Null,
                                }).collect::<Vec<_>>();
                                if !local_first && values.iter().any(|v| !v.is_string()) {
                                    Response::Error { message: "no such field".into() }
                                } else {
                                    Response::Cli { json: Value::Array(values) }
                                }
                            })
                        }
                        Request::Cli { query: CliQuery::FileGet { ref reference } } if reference == FILE => {
                            Response::Cli { json: json!({"content": STANDARD.encode(b"local\0bytes")}) }
                        }
                        Request::Cli { query: CliQuery::FileGet { ref reference } } if reference == INCOMPLETE => {
                            Response::Cli { json: json!({}) }
                        }
                        _ => panic!("unexpected Passwords request for {argv:?}"),
                    };
                    stream.write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes()).await?;
                }
                event = self.events.recv() => {
                    let ControlEvent::ClientPerformRequested(call) = event.ok_or("Rex disconnected")?.event else { continue };
                    assert!(asked, "desktop contacted before Passwords");
                    assert_eq!(call.session_id.as_ref(), (!self.session.is_empty()).then_some(&self.session));
                    assert_eq!(call.block_id.as_ref(), Some(&self.block));
                    assert_eq!(call.requester.principal.kind, "peer");
                    if !matches!(&exchange, Some(Desktop::Transfer(_))) {
                        assert_eq!(call.action, "olo.op");
                    }
                    let args = call.args.ok_or("missing command")?;
                    let answer = match exchange.take().expect("unexpected desktop request") {
                        Desktop::Reply(expected, answer) => {
                            assert_eq!(args, expected);
                            answer
                        }
                        Desktop::Inject(refs) => desktop_inject(dir, &args, refs).await?,
                        Desktop::Transfer(mut steps) => {
                            let (action, expected, answer) = steps.pop_front().unwrap();
                            assert_eq!(call.action, action);
                            assert_eq!(args, expected);
                            if !steps.is_empty() {
                                exchange = Some(Desktop::Transfer(steps));
                            }
                            answer
                        }
                    };
                    self.desktop.client_reply_ok(&call.call_id, answer).await?;
                }
                result = &mut finished => {
                    let out = result?;
                    assert!(asked && exchange.is_none(), "missing request for {argv:?}: {out:?}");
                    return Ok(out);
                }
            }
        }
    }
}

/// Give the actual bridge input to a second olo-op. Its Passwords socket,
/// home and working folder are separate from the host's.
async fn desktop_inject(root: &Path, args: &Value, refs: &[String]) -> Result<Value> {
    assert_eq!(args, &inject(&refs.iter().map(String::as_str).collect::<Vec<_>>()));
    let input = STANDARD.decode(args["stdin"].as_str().unwrap())?;
    // Leave room for /dXXXX/k.sock within Scratch's socket path limit.
    let desktop = tempfile::Builder::new().prefix("d").rand_bytes(4).tempdir_in(root)?;
    let dir = desktop.path();
    let socket = dir.join("k.sock");
    let passwords = UnixListener::bind(&socket)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-op"))
        .arg("inject")
        .env_clear()
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("TMPDIR", dir)
        .env("OLO_REX_REMOTE_HOST", "test-host")
        .env("OLO_REX_OP_DIR", dir)
        .env("OLO_KEYCHAIN_SOCKET", socket)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child.stdin.take().unwrap().write_all(&input).await?;
    let finished = child.wait_with_output();
    tokio::pin!(finished);
    let (mut stream, _) = tokio::select! {
        pair = passwords.accept() => pair?,
        result = &mut finished => panic!("desktop op exited before asking Passwords: {:?}", result?),
    };
    let mut line = String::new();
    BufReader::new(&mut stream).read_line(&mut line).await?;
    let request = serde_json::from_str(&line)?;
    let Request::Cli { query: CliQuery::Resolve { ref references, local_first: false } } = request else {
        panic!("expected a local lookup on the desktop");
    };
    assert_eq!(references, refs);
    let values = (0..refs.len()).map(|n| format!("value{n}")).collect::<Vec<_>>();
    let reply = Response::Cli { json: json!(values) };
    stream.write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes()).await?;
    let output = finished.await?;
    assert!(output.status.success(), "{output:?}");
    Ok(json!({"ok": true, "stdout": String::from_utf8(output.stdout)?}))
}

fn inject(references: &[&str]) -> Value {
    let input = references.iter().map(|r| format!("{{{{ {r} }}}}")).collect::<Vec<_>>().join("\0");
    json!({"args": ["inject"], "stdin": STANDARD.encode(input)})
}

/// Fails the test when this client is asked anything. Ends with its connection.
async fn not_asked(events: &mut Events) {
    while let Some(event) = events.recv().await {
        assert!(!matches!(event.event, ControlEvent::ClientPerformRequested(_)), "sent to the second desktop");
    }
}

fn succeeds(out: Output, expected: &[u8]) {
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, expected);
}

#[tokio::test]
async fn plain_op_injects_a_hosts_env_example_with_the_desktops_passwords() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        let refs = (0..96).map(|n| format!("op://work/item{n}/key")).collect::<Vec<_>>();
        let input = (0..96).map(|n| format!("KEY_{n}=op://$OP_DEV_VAULT/item{n}/key\n")).collect::<String>();
        let expected = (0..96).map(|n| format!("KEY_{n}=value{n}\n")).collect::<String>();
        let source = shell.server.dir.join(".env.example");
        let destination = shell.server.dir.join(".env");
        fs::write(&source, &input)?;
        let out = shell.run(&["op", "inject", "-i", ".env.example"], "", Some(Response::NotSetUp), Some(Desktop::Inject(&refs))).await?;
        succeeds(out, expected.as_bytes());
        fs::write(&destination, "old contents")?;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o644))?;
        let command = ["op", "inject", "-f", "-i", ".env.example", "-o", ".env"];
        let out = shell.run(&command, "", Some(Response::NotSetUp), Some(Desktop::Inject(&refs))).await?;
        succeeds(out, b".env\n");
        assert_eq!(fs::read(&destination)?, expected.as_bytes());
        assert_eq!(fs::symlink_metadata(&destination)?.permissions().mode() & 0o7777, 0o600);
        assert_eq!(fs::read(&source)?, input.as_bytes());
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn plain_op_sends_only_missing_references_to_the_attached_desktop() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        let other = "op://work/another/key";
        let input = format!("host={{{{ {LOCAL} }}}} {{{{ {REMOTE} }}}} {{{{ {LOCAL} }}}} {{{{ {other} }}}} {{{{ {REMOTE} }}}}");
        let exchange = Desktop::Reply(inject(&[REMOTE, other, REMOTE]), json!({"ok": true, "stdout": "first\0two\nlines\0first"}));
        let out = shell.run(&["op", "inject"], &input, None, Some(exchange)).await?;
        succeeds(out, b"host=host-only first host-only two\nlines first");
        succeeds(shell.run(&["op", "read", LOCAL], "", None, None).await?, b"host-only\n");
        succeeds(shell.run(&["op", "read", FILE], "", None, None).await?, b"local\0bytes");
        let exchange = Desktop::Reply(json!({"args": ["read", REMOTE, "--no-newline"]}), json!({"ok": true, "stdout": "desktop"}));
        succeeds(shell.run(&["op", "read", REMOTE, "--no-newline"], "", None, Some(exchange)).await?, b"desktop");
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn an_inherited_pane_can_read_a_binary_reply_from_only_its_chosen_desktop() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        let (second, _, _) = shell.server.session(&shell.desktop, "second").await?;
        shell.desktop.session_attach(&second).await?;
        let (other, _events) = shell.server.connect().await?;
        Shell::attach(&other, &second, None).await?;
        // A background shell remembers a pane that no longer exists.
        shell.block = "block:11111111-1111-7111-8111-111111111111".into();
        shell.session.clear();
        shell.settings.push(("REX_CLIENT", shell.desktop.client_id().unwrap().into()));
        let steps = [
            ("olo.op", json!({"args":["read", REMOTE, "--no-newline"]}), json!({"pending":"approval"})),
            ("olo.wait", json!({"id":"approval"}), json!({"ok":true, "files":[{"id":"print", "stdout":true, "size":4}]})),
            ("olo.file", json!({"id":"print", "offset":0}), json!({"ok":true, "count":2, "base64":STANDARD.encode([255, 0]), "done":false})),
            ("olo.file", json!({"id":"print", "offset":2}), json!({"ok":true, "count":2, "base64":STANDARD.encode([1, 2]), "done":true})),
        ];
        let out = shell.run(&["op", "read", REMOTE, "-o", "download"], "", None, Some(Desktop::Transfer(steps.into()))).await?;
        succeeds(out, b"download\n");
        assert_eq!(fs::read(shell.server.dir.join("download"))?, [255, 0, 1, 2]);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn a_lookup_and_all_that_follows_it_go_to_the_client_that_serves_the_desktop() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        // The Rex app and the OTalk one both show this pane. The one that
        // doesn't serve connected last.
        let (other, mut events) = shell.server.connect().await?;
        Shell::attach(&other, &shell.session, Some("desktop:one")).await?;
        Shell::attach(&shell.desktop, &shell.session, Some("desktop:one serving:5")).await?;
        let steps = [
            ("olo.op", json!({"args":["read", REMOTE, "--no-newline"]}), json!({"pending":"approval"})),
            ("olo.wait", json!({"id":"approval"}), json!({"ok":true, "files":[{"id":"print", "stdout":true, "size":2}]})),
            ("olo.file", json!({"id":"print", "offset":0}), json!({"ok":true, "count":2, "base64":STANDARD.encode([255, 0]), "done":true})),
        ];
        let out = tokio::select! {
            result = shell.run(&["op", "read", REMOTE, "-o", "download"], "", None, Some(Desktop::Transfer(steps.into()))) => result?,
            _ = not_asked(&mut events) => panic!("second desktop disconnected"),
        };
        succeeds(out, b"download\n");
        assert_eq!(fs::read(shell.server.dir.join("download"))?, [255, 0]);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn an_attachment_reply_without_content_keeps_the_saved_copy() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        let path = shell.server.dir.join("saved");
        fs::write(&path, "saved bytes")?;
        let out = shell.run(&["op", "read", INCOMPLETE, "-f", "-o", "saved"], "", None, None).await?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert_eq!(fs::read(path)?, b"saved bytes");
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn refusals_stop_op_before_it_replaces_an_existing_file() -> Result {
    timeout(Duration::from_secs(45), async {
        let Some(mut shell) = Shell::start().await? else { return Ok(()) };
        let path = shell.server.dir.join("kept");
        fs::write(&path, "previous contents")?;
        let input = format!("private={{{{ {LOCAL} }}}}/{{{{ {REMOTE} }}}}");
        let command = ["op", "inject", "-f", "-o", "kept"];
        for error in [Response::Locked, Response::Declined, Response::Error { message: "unreadable account".into() }] {
            let out = shell.run(&command, &input, Some(error), None).await?;
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
            assert_eq!(fs::read_to_string(&path)?, "previous contents");
        }
        let out = shell.run(&["olo-op", "inject"], &input, Some(Response::NotSetUp), None).await?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        for (key, value) in [("OLO_SCREEN", "private"), ("OP_ACCOUNT", "chosen"), ("REX_CLIENT", "client:missing")] {
            shell.settings.push((key, value.to_owned()));
            let out = shell.run(&command, &input, Some(Response::NotSetUp), None).await?;
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
            assert_eq!(fs::read_to_string(&path)?, "previous contents");
            shell.settings.clear();
        }
        let refusal = json!({"ok": false, "stderr": "desktop refused\n", "data": {"code": 69}});
        let out = shell.run(&command, &input, None, Some(Desktop::Reply(inject(&[REMOTE]), refusal))).await?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert_eq!(fs::read_to_string(&path)?, "previous contents");

        let other = "op://work/another/key";
        let short = Desktop::Reply(inject(&[REMOTE, other]), json!({"ok": true, "stdout": "only one value"}));
        let out = shell.run(&command, &format!("{input} {{{{ {other} }}}}"), None, Some(short)).await?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert_eq!(fs::read_to_string(&path)?, "previous contents");

        // Two desktops watching the same pane. Neither may receive the lookup.
        let (second, mut events) = shell.server.connect().await?;
        Shell::attach(&second, &shell.session, None).await?;
        let out = tokio::select! {
            result = shell.run(&command, &input, None, None) => result?,
            _ = not_asked(&mut events) => panic!("second desktop disconnected"),
        };
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert_eq!(fs::read_to_string(&path)?, "previous contents");
        Ok(())
    })
    .await?
}
