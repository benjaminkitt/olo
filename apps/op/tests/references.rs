//! `op inject`, `op read`, `op run` and `op document get` as 1Password's
//! pages describe them, and what every command does when its output
//! can't be written, run as built against a stand-in Passwords on a
//! socket of the test's own (never a live Passwords).

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use base64::Engine;
use olo_keychain::{CliQuery, Request, Response};

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

/// How long olo-op, or a wait for it to ask Passwords, may take before
/// the test calls it hung.
const HANG_GUARD: Duration = Duration::from_secs(75);

/// What the stand-in sends for an ordinary document.
const DOCUMENT: &str = "the document";

/// A folder of this run's own, with room for its socket's name.
fn scratch() -> tempfile::TempDir {
    test_dir::with_limit("op-", 107 - "/k.sock".len())
}

/// Whether the file system of `dir` swaps two names in one step
/// (RENAME_EXCHANGE), which `document get` needs to save over an empty
/// file without --force.
fn exchanges(dir: &Path) -> bool {
    let (a, b) = (dir.join("probe-a"), dir.join("probe-b"));
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    let name = |path: &Path| std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let (from, to) = (name(&a), name(&b));
    // SAFETY: two NUL-terminated paths that outlive the call.
    let swapped = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_EXCHANGE) } == 0;
    let error = std::io::Error::last_os_error();
    assert!(swapped || matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)), "RENAME_EXCHANGE: {error}");
    std::fs::remove_file(&a).unwrap();
    std::fs::remove_file(&b).unwrap();
    swapped
}

/// A hold on the stand-in's next answer: it says when op has asked, then
/// waits for the word to answer.
type Hold = Option<(Sender<()>, Receiver<()>)>;

/// The stand-in records requests for references, documents and items. It returns
/// values from `secrets` or the reference in brackets, and `DOCUMENT` for
/// ordinary documents. Only attachments exist on `op://dev/files`. It also
/// answers list and get requests and returns an SSH item after a change.
/// Its socket listens before op starts so op never launches Passwords.
/// Dropping the stand-in ends its thread.
struct Passwords {
    socket: PathBuf,
    asked: Arc<Mutex<Vec<String>>>,
    held: Arc<Mutex<Hold>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Passwords {
    fn start(dir: &Path, secrets: &[(&str, &str)]) -> Passwords {
        let socket = dir.join("k.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let secrets: HashMap<String, String> = secrets.iter().map(|(r, v)| (r.to_string(), v.to_string())).collect();
        let (asked, held, stop) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::<Hold>::new(None)), Arc::new(AtomicBool::new(false)));
        let (log, hold, stopped) = (asked.clone(), held.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let reply = match serde_json::from_str(&line) {
                    Ok(Request::Cli { query: CliQuery::Resolve { ref references, .. } }) if references.iter().any(|r| r.starts_with("op://dev/files/")) => {
                        Response::Error { message: format!("{}: no field of that name", references[0]) }
                    }
                    Ok(Request::Cli { query: CliQuery::Resolve { ref references, .. } }) => {
                        log.lock().unwrap().extend(references.iter().cloned());
                        let values = references.iter().map(|r| serde_json::Value::String(secrets.get(r).cloned().unwrap_or_else(|| format!("[{r}]")))).collect();
                        Response::Cli { json: serde_json::Value::Array(values) }
                    }
                    Ok(Request::Cli { query: CliQuery::FileGet { ref reference } }) if reference.ends_with("/late.pem") => {
                        Response::Cli { json: serde_json::json!({ "pending": "“late.pem” isn’t here yet" }) }
                    }
                    Ok(Request::Cli { query: CliQuery::FileGet { ref reference } }) if reference.contains("/here.pem") => {
                        Response::Cli { json: serde_json::json!({ "content": base64::engine::general_purpose::STANDARD.encode(DOCUMENT) }) }
                    }
                    Ok(Request::Cli { query: CliQuery::FileGet { ref reference } }) if reference.contains("/gone.pem") => Response::Error { message: "gone.pem: no file of that name".into() },
                    Ok(Request::Cli { query: CliQuery::DocumentGet { ref item, .. } }) => {
                        log.lock().unwrap().push(format!("document {item}"));
                        let json = match item.as_str() {
                            "incomplete" => serde_json::json!({}),
                            "wrong-type" => serde_json::json!({"content": false}),
                            "empty" => serde_json::json!({"content": ""}),
                            _ => serde_json::json!({"content": base64::engine::general_purpose::STANDARD.encode(DOCUMENT)}),
                        };
                        Response::Cli { json }
                    }
                    Ok(Request::Cli { query: CliQuery::Delete { archive, .. } }) => {
                        log.lock().unwrap().push(if archive { "archive" } else { "delete" }.into());
                        Response::Cli { json: serde_json::Value::Null }
                    }
                    Ok(Request::Cli { ref query }) => {
                        let action = match query {
                            CliQuery::Create { dry_run: true, .. } | CliQuery::Edit { dry_run: true, .. } => "preview",
                            CliQuery::Create { .. } | CliQuery::Edit { .. } => "save",
                            CliQuery::Item { include_archive: true, .. } => "include archive",
                            _ => "query",
                        };
                        log.lock().unwrap().push(action.into());
                        match listed(query) {
                            Some(json) => Response::Cli { json },
                            None => Response::Error { message: "unexpected request to the stand-in".into() },
                        }
                    }
                    _ => Response::Error { message: "unexpected request to the stand-in".into() },
                };
                if let Some((asked, go)) = hold.lock().unwrap().take() {
                    let _ = asked.send(());
                    let _ = go.recv_timeout(HANG_GUARD);
                }
                let _ = writeln!(stream, "{}", serde_json::to_string(&reply).unwrap());
            }
        });
        Passwords { socket, asked, held, stop, thread: Some(thread) }
    }

    /// What it was asked for since the last call.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// `olo-op ARGS` (as `op` runs it), with the stand-in holding its
    /// answer to op's request while `meanwhile` runs.
    fn holding(&self, dir: &Path, args: &[&str], meanwhile: impl FnOnce()) -> Output {
        let (asked, waiting) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel();
        *self.held.lock().unwrap() = Some((asked, gone));
        std::thread::scope(|s| {
            let run = s.spawn(|| op(self, dir, &[], args, ""));
            waiting.recv_timeout(HANG_GUARD).expect("op asked Passwords");
            meanwhile();
            go.send(()).unwrap();
            run.join().unwrap()
        })
    }
}

impl Drop for Passwords {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\nfixture key data\n-----END PRIVATE KEY-----\n";

/// Passwords includes the public details and a second encoding of the private key.
fn ssh_item() -> serde_json::Value {
    serde_json::json!({
        "id": "k1", "title": "deploy", "vault": { "id": "v1", "name": "dev" }, "category": "SSH_KEY",
        "fields": [
            { "id": "public_key", "label": "public key", "type": "STRING", "value": "ssh-ed25519 public" },
            { "id": "fingerprint", "label": "fingerprint", "type": "STRING", "value": "SHA256:example" },
            { "id": "private_key", "label": "private key", "type": "SSHKEY", "value": PRIVATE_KEY, "ssh_formats": { "openssh": { "value": "openssh key data" } } },
            { "id": "key_type", "label": "key type", "type": "STRING", "value": "Ed25519" },
        ],
    })
}

/// The stand-in's answers to item and list commands.
fn listed(query: &CliQuery) -> Option<serde_json::Value> {
    let vault = serde_json::json!({ "id": "v1", "name": "dev", "content_version": 3 });
    let stamp = "2026-12-01T10:00:00Z";
    let item = serde_json::json!({
        "id": "i1", "title": "db", "vault": vault, "category": "LOGIN", "version": 2, "created_at": stamp, "updated_at": stamp,
        "fields": [
            { "id": "username", "label": "username", "type": "STRING", "purpose": "USERNAME", "value": "dana" },
            { "id": "password", "label": "password", "type": "STRING", "purpose": "PASSWORD", "value": "s3cret" },
            { "id": "token", "label": "token", "type": "CONCEALED", "value": "api-token" },
            { "id": "otp", "label": "one-time password", "type": "OTP", "value": "otpauth://totp/db", "totp": "123456" },
            { "id": "card", "label": "number", "type": "CREDIT_CARD_NUMBER", "value": "1234" },
            { "id": "legacy", "label": "legacy", "type": "UNKNOWN", "value": "imported" },
            { "id": "new", "label": "new", "type": "FUTURE_TYPE", "value": "new secret", "section": { "id": "extra", "label": "Extra" } },
            { "id": "notesPlain", "label": "notesPlain", "type": "STRING", "purpose": "NOTES", "value": "memo" },
        ],
        "sections": [{ "id": "extra", "label": "Extra" }], "urls": [{ "label": "website", "href": "https://db.example", "primary": true }],
    });
    Some(match query {
        CliQuery::Accounts => serde_json::json!([{ "url": "my.example", "email": "dana@example.com", "user_uuid": "U1", "account_uuid": "A1" }]),
        CliQuery::Vaults => serde_json::json!([vault, { "id": "vault-two", "name": "Private Docs" }, { "id": "v3", "name": "" }]),
        CliQuery::Items { .. } => serde_json::json!([item]),
        CliQuery::Create { change, dry_run, .. } if change.category.as_deref() == Some("SSH Key") => {
            let mut key = ssh_item();
            if *dry_run {
                key["id"] = serde_json::Value::Null;
            }
            key
        }
        CliQuery::Item { item, .. } | CliQuery::Edit { item, .. } | CliQuery::Move { item, .. } | CliQuery::Unarchive { item, .. } if item == "deploy" => ssh_item(),
        CliQuery::Item { .. } => item,
        CliQuery::Documents { .. } => serde_json::json!([{ "id": "d1", "title": "notes", "vault": vault, "updated_at": stamp }]),
        CliQuery::Template { .. } => serde_json::json!({ "title": "", "category": "LOGIN", "fields": [] }),
        _ => return None,
    })
}

/// How many crash reports were filed in the state folder op is given.
fn reports(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("state/olo/crashes")).map_or(0, Iterator::count)
}

/// What op reads on its standard input.
enum Stdin<'a> {
    Text(&'a str),
    /// A terminal (the other side of a pseudo-terminal the test holds).
    Terminal(OwnedFd),
}

/// Where op's standard output goes.
#[derive(Clone, Copy)]
enum Stdout {
    File,
    Pipe,
    /// `/dev/full`, where every write fails.
    Full,
    /// A pipe whose reader has gone before op starts.
    Closed,
}

/// `olo-op ARGS` in `dir`, with only `env` and the stand-in's socket in its
/// environment, `input` on its standard input and a umask of 077, in a
/// process group of its own, its output taken in a file.
fn op(passwords: &Passwords, dir: &Path, env: &[(&str, &str)], args: &[&str], input: &str) -> Output {
    op_to(passwords, dir, env, args, Stdin::Text(input), Stdout::File)
}

/// `olo-op ARGS` in `dir` with a terminal as its standard input, on which
/// `typed` was typed before it started.
fn typing(passwords: &Passwords, dir: &Path, args: &[&str], typed: &str) -> Output {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills in two new descriptors, which are then ours.
    let opened = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) };
    assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    (&master).write_all(typed.as_bytes()).unwrap();
    let output = op_to(passwords, dir, &[], args, Stdin::Terminal(slave), Stdout::File);
    drop(master);
    output
}

/// `op`, with its standard input text or a terminal, and its standard
/// output a file or a pipe. What op wrote is read once it has ended,
/// without waiting for more: a command op ran that still holds its
/// output can't hold up the test.
fn op_to(passwords: &Passwords, dir: &Path, env: &[(&str, &str)], args: &[impl AsRef<std::ffi::OsStr> + std::fmt::Debug], stdin: Stdin, stdout: Stdout) -> Output {
    let file = |bytes: &[u8]| {
        let mut file = tempfile::tempfile_in(dir).unwrap();
        file.write_all(bytes).unwrap();
        file.rewind().unwrap();
        file
    };
    let stdin = match stdin {
        Stdin::Text(input) => Stdio::from(file(input.as_bytes())),
        Stdin::Terminal(terminal) => Stdio::from(terminal),
    };
    let stderr = file(b"");
    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-op"));
    command
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .env("OLO_KEYCHAIN_SOCKET", &passwords.socket)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir)
        .current_dir(dir)
        .process_group(0)
        .stdin(stdin)
        .stderr(stderr.try_clone().unwrap());
    let (out_file, out_pipe) = match stdout {
        Stdout::File => {
            let out = file(b"");
            command.stdout(out.try_clone().unwrap());
            (Some(out), None)
        }
        Stdout::Pipe => {
            let (reader, writer) = std::io::pipe().unwrap();
            command.stdout(writer);
            (None, Some(reader))
        }
        Stdout::Full => {
            command.stdout(File::options().write(true).open("/dev/full").unwrap());
            (None, None)
        }
        Stdout::Closed => {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            command.stdout(writer);
            (None, None)
        }
    };
    // SAFETY: umask in the child before exec is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    let status = wait(&mut child, args);
    let read = |mut from: File| {
        let mut bytes = Vec::new();
        from.rewind().unwrap();
        from.read_to_end(&mut bytes).unwrap();
        bytes
    };
    let stdout = match (out_file, out_pipe) {
        (Some(out), _) => read(out),
        (_, Some(mut reader)) => {
            // SAFETY: fcntl on a descriptor of ours.
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            let mut bytes = Vec::new();
            if let Err(e) = reader.read_to_end(&mut bytes) {
                assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}");
            }
            bytes
        }
        (None, None) => Vec::new(),
    };
    Output { status, stdout, stderr: read(stderr) }
}

/// Waits for op's end on a pidfd, without reaping it before then: op's
/// PID, which is also its group's id, stays ours until `child.wait`.
/// When the hang guard ends the wait, op's whole group goes, with the
/// command op run started.
fn wait(child: &mut Child, args: &[impl std::fmt::Debug]) -> ExitStatus {
    // SAFETY: the child isn't reaped yet, and a descriptor pidfd_open
    // returns is ours to own.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) } as i32;
    assert!(raw >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // SAFETY: one writable entry, and fd stays open.
        let n = unsafe { libc::poll(&mut poll, 1, left.as_millis().try_into().unwrap_or(i32::MAX)) };
        if n > 0 {
            return child.wait().unwrap();
        }
        if n == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    // SAFETY: op isn't reaped, so its group's id is still ours.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
    panic!("hang guard: olo-op {args:?} didn't end within {HANG_GUARD:?}");
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn stdout(passwords: &Passwords, dir: &Path, args: &[&str]) -> String {
    let output = op(passwords, dir, &[], args, "");
    assert!(output.status.success() && output.stderr.is_empty(), "{args:?}: {}", stderr(&output));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn item_output_hides_ssh_private_keys() {
    let dir = scratch();
    let reference = "op://dev/deploy/private key";
    let passwords = Passwords::start(dir.path(), &[(reference, PRIVATE_KEY)]);
    let run = |args: &[&str]| stdout(&passwords, dir.path(), args);
    let hint = "[use 'op item get k1 --reveal' to reveal]";
    for args in [
        &["item", "edit", "deploy", "--ssh-generate-key=ed25519"][..],
        &["item", "create", "--category=SSH Key", "--title=deploy", "--ssh-generate-key=ed25519"],
        &["item", "move", "deploy", "--destination-vault=dev"],
        &["item", "unarchive", "deploy"],
        &["item", "get", "deploy"],
    ] {
        let text = run(args);
        assert!(!text.contains("PRIVATE KEY") && !text.contains("key data"), "{args:?} printed private key material");
        for visible in [hint, "ssh-ed25519 public", "SHA256:example", "Ed25519"] {
            assert!(text.contains(visible), "{args:?} omitted {visible}");
        }
    }
    assert_eq!(run(&["item", "get", "deploy", "--fields=type=SSHKEY,public_key"]), format!("{hint},ssh-ed25519 public\n"));
    assert_eq!(run(&["item", "get", "deploy", "--fields=private_key", "--reveal"]), format!("{PRIVATE_KEY}\n"));
    assert!(run(&["item", "get", "deploy", "--reveal"]).contains(PRIVATE_KEY));
    assert_eq!(run(&["read", "-n", reference]), PRIVATE_KEY);
    let json = |args: &[&str]| serde_json::from_str::<serde_json::Value>(&run(args)).unwrap();
    assert_eq!(json(&["item", "get", "deploy", "--format=json"]), ssh_item());
    assert_eq!(json(&["item", "get", "deploy", "--format=json", "--fields=private_key"]), ssh_item()["fields"][2]);
}

#[test]
fn item_output_hides_text_passwords_and_unknown_field_types() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let run = |args: &[&str]| stdout(&passwords, dir.path(), args);
    let fields = "--fields=username,password,token,otp,card,legacy,new,notesPlain";
    let hint = "[use 'op item get i1 --reveal' to reveal]";
    assert_eq!(run(&["item", "get", "db", fields]), format!("dana,{},memo\n", [hint; 6].join(",")));
    let text = run(&["item", "get", "db"]);
    assert_eq!(text.matches(hint).count(), 6);
    assert!(!text.contains("s3cret") && !text.contains("new secret"));
    assert_eq!(run(&["item", "get", "db", fields, "--reveal"]), "dana,s3cret,api-token,otpauth://totp/db,1234,imported,new secret,memo\n");
    assert_eq!(run(&["item", "get", "db", "--otp"]), "123456\n");
}

#[test]
fn only_the_last_switch_can_reveal_a_field_or_print_a_code() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let run = |args: &[&str]| stdout(&passwords, dir.path(), args);
    // Leave the relative dates in the heading out of the comparison.
    let fields_of = |args: &[&str]| run(args).split_once("Fields:\n").unwrap().1.to_owned();
    for key in ["db", "deploy"] {
        let hidden = fields_of(&["item", "get", key]);
        assert_eq!(fields_of(&["item", "get", key, "--reveal=false"]), hidden);
        assert_eq!(fields_of(&["item", "get", key, "--reveal", "--reveal=false"]), hidden);
        assert_eq!(fields_of(&["item", "get", key, "--otp=true", "--otp=false"]), hidden);
    }
    for (key, fields) in [("db", "--fields=password,token"), ("deploy", "--fields=private_key")] {
        assert_eq!(run(&["item", "get", key, fields, "--reveal=true", "--reveal=false"]), run(&["item", "get", key, fields]));
        assert_eq!(run(&["item", "get", key, fields, "--reveal=false", "--reveal=true"]), run(&["item", "get", key, fields, "--reveal"]));
    }
    assert_eq!(run(&["item", "get", "db", "--otp=false", "--otp"]), "123456\n");
}

#[test]
fn previews_do_not_point_at_a_saved_item() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let run = |args: &[&str]| stdout(&passwords, dir.path(), args);
    for args in [&["item", "create", "--category=SSH Key"][..], &["item", "edit", "deploy"]] {
        let preview = run(&[args, &["--dry-run", "--reveal=false"]].concat());
        assert!(preview.contains("[concealed]") && !preview.contains("item get") && !preview.contains("key data"));
        assert!(run(&[args, &["--dry-run=true", "--reveal"]].concat()).contains(PRIVATE_KEY));
        assert!(run(&[args, &["--dry-run", "--dry-run=false"]].concat()).contains("op item get k1 --reveal"));
        assert_eq!(passwords.asked(), ["preview", "preview", "save"]);
    }
}

#[test]
fn a_non_utf8_argument_is_rejected_without_printing_it_or_crashing() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let args = [OsStr::new("inject"), OsStr::new("-i"), OsStr::from_bytes(b"private-\xff")];
    let output = op_to(&passwords, dir.path(), &[], &args, Stdin::Text(""), Stdout::File);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.starts_with("[ERROR]") && error.contains("UTF-8") && !error.contains("private-"), "{error}");
    assert!(output.stdout.is_empty() && passwords.asked().is_empty());
    assert_eq!(reports(dir.path()), 0);
}

#[test]
fn invalid_switches_stop_even_help_and_version_before_any_output() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[]);
    std::fs::create_dir_all(dir.join("config/tabula")).unwrap();
    for args in [
        &["--version", "--reveal=maybe"][..],
        &["--help", "--otp="],
        &["item", "get", "db", "--reveal=maybe", "--reveal=false"],
        &["item", "edit", "deploy", "--favorite=maybe"],
        &["read", "op://dev/db/password", "--force=maybe", "-o", "copy"],
        &["run", "--no-masking=maybe", "--", "/usr/bin/printf", "ran"],
    ] {
        let output = op(&passwords, dir, &[], args, "");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty() && stderr(&output).contains("true or false") && !stderr(&output).contains("maybe"), "{args:?}");
        assert!(passwords.asked().is_empty() && !dir.join("copy").exists());
    }
    assert!(!dir.join("config/olo").exists());
    assert_eq!(stdout(&passwords, dir, &["run", "--", "/usr/bin/printf", "%s", "--otp=maybe"]), "--otp=maybe");
}

#[test]
fn an_unknown_option_cannot_swallow_the_next_switch() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[]);
    std::fs::create_dir_all(dir.join("config/tabula")).unwrap();
    for args in [
        &["item", "get", "db", "--reveal", "--typo", "--reveal=false"][..],
        &["item", "get", "deploy", "--reveal", "-z", "--reveal=false"],
        &["item", "get", "db", "--otp", "--typo", "--otp=false"],
        &["item", "edit", "deploy", "--typo=fixture", "--dry-run"],
        &["--help", "--typo"],
        &["--typo=fixture", "--version"],
    ] {
        let output = op(&passwords, dir, &[], args, "");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty() && stderr(&output).contains("unknown") && !stderr(&output).contains("fixture"), "{args:?}");
        assert!(passwords.asked().is_empty());
    }
    assert!(!dir.join("config/olo").exists());
    assert_eq!(stdout(&passwords, dir, &["run", "--", "/usr/bin/printf", "%s", "--typo"]), "--typo");
}

#[test]
fn help_and_diagnostics_identify_unsupported_options_without_printing_values() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let help = stdout(&passwords, dir.path(), &["--help"]);
    for option in ["--config", "--encoding", "--session"] {
        let attached = format!("{option}=fixture");
        for args in [&[option, "fixture"][..], &[attached.as_str(), "--help"], &[option]] {
            let out = op(&passwords, dir.path(), &[], args, "");
            assert_eq!(out.status.code(), Some(1));
            let error = stderr(&out);
            assert!(error.contains(option) && error.contains("does not support") && !error.contains("fixture"), "{error}");
            assert!(out.stdout.is_empty());
        }
        assert!(help.lines().any(|line| line.contains(option) && line.contains("does not support")), "{option}");
    }
    assert!(passwords.asked().is_empty());
}

#[test]
fn a_missing_template_file_name_cannot_turn_an_edit_into_a_piped_edit() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    for args in [&["item", "edit", "db", "--template"][..], &["item", "create", "--template="], &["item", "edit", "db", "--template=old", "--template"]] {
        let out = op(&passwords, dir.path(), &[], args, r#"{"title":"from stdin"}"#);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr(&out).contains("--template") && out.stdout.is_empty() && passwords.asked().is_empty(), "{args:?}");
    }
}

#[test]
fn a_bad_format_stops_before_any_command_or_output() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[]);
    std::fs::create_dir_all(dir.join("config/tabula")).unwrap();
    for args in [
        &["item", "get", "db", "--reveal", "--format", "--reveal=false"][..],
        &["item", "get", "db", "--otp", "--format", "--otp=false"],
        &["item", "get", "deploy", "--format="],
        &["item", "edit", "deploy", "--format=fixture", "--format", "json"],
        &["item", "get", "db", "--format=json", "-format", "fixture"],
        &["inject", "-o", "copy", "--format", "fixture"],
        &["run", "--format=fixture", "--", "/usr/bin/printf", "ran"],
        &["--help", "--format", "--"],
        &["--version", "--format=fixture"],
    ] {
        let output = op(&passwords, dir, &[("OP_FORMAT", "human")], args, "text");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty() && stderr(&output).contains("--format") && !stderr(&output).contains("fixture"), "{args:?}");
        assert!(passwords.asked().is_empty() && !dir.join("copy").exists());
    }
    assert!(!dir.join("config/olo").exists());
    assert_eq!(stdout(&passwords, dir, &["run", "--", "/usr/bin/printf", "%s", "--format=fixture"]), "--format=fixture");
}

#[test]
fn a_missing_format_cannot_fall_back_to_json_from_the_environment() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let missing = op(&passwords, dir.path(), &[("OP_FORMAT", "json")], &["item", "get", "db", "--format"], "");
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty() && stderr(&missing).contains("--format") && passwords.asked().is_empty());

    let get = |format: &str, args: &[&str]| {
        let args = [&["item", "get", "db", "--fields=username"][..], args].concat();
        let output = op(&passwords, dir.path(), &[("OP_FORMAT", format)], &args, "");
        assert!(output.status.success(), "{}", stderr(&output));
        output.stdout
    };
    let json = get("json", &[]);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&json).unwrap()["value"], "dana");
    assert_eq!(get("human", &["--format=human", "--format", "JsOn"]), json);
    assert_eq!(get("json", &["--format=json", "-format=HuMaN"]), b"dana\n");
    assert_eq!(get("human", &["--account", "--format=fixture"]), b"dana\n");
}

#[test]
fn help_and_version_leave_the_configuration_alone() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[]);
    let old = dir.join("config/tabula");
    std::fs::create_dir_all(&old).unwrap();
    let run = |args: &[&str]| stdout(&passwords, dir, args);
    let version = run(&["--version"]);
    assert!(!version.trim().is_empty());
    let help = run(&["--help"]);
    assert!(help.contains("Usage:") && version != help);
    assert_eq!(run(&["--version=false", "-v"]), version);
    assert_eq!(run(&["--version", "-v=false"]), help);
    assert_eq!(run(&["item", "-h=false", "--help=true"]), help);
    assert!(!old.is_symlink() && !dir.join("config/olo").exists());
    assert!(passwords.asked().is_empty());
    run(&["item", "get", "db", "--help=false"]);
    assert!(dir.join("config/olo").is_dir());
    assert_eq!(passwords.asked(), ["query"]);
}

#[test]
fn false_leaves_files_and_masking_in_place() {
    let dir = scratch();
    let dir = dir.path();
    let reference = "op://dev/db/token";
    let passwords = Passwords::start(dir, &[(reference, "fixture")]);
    std::fs::write(dir.join("kept"), "keep").unwrap();
    let output = op(&passwords, dir, &[], &["read", reference, "-o", "kept", "-f", "--force=false"], "");
    assert!(!output.status.success() && passwords.asked().is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("kept")).unwrap(), "keep");
    let output = op(&passwords, dir, &[("TEST_VALUE", reference)], &["run", "--no-masking=false", "--", "/usr/bin/printenv", "TEST_VALUE"], "");
    assert_eq!(output.stdout, b"<concealed by 1Password>\n");
    assert_eq!(stdout(&passwords, dir, &["read", reference, "-n", "--no-newline=false"]), "fixture\n");
    assert_eq!(op(&passwords, dir, &[], &["inject", "--strict=false"], "text").stdout, b"text");
}

#[test]
fn archive_switches_override_the_environment_and_earlier_values() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    stdout(&passwords, dir.path(), &["item", "get", "db"]);
    assert_eq!(passwords.asked(), ["query"]);
    for flags in [&[][..], &["--include-archive=false"], &["--include-archive=no", "--include-archive"]] {
        let output = op(&passwords, dir.path(), &[("OP_INCLUDE_ARCHIVE", "true")], &[&["item", "get", "db"][..], flags].concat(), "");
        assert!(output.status.success());
    }
    stdout(&passwords, dir.path(), &["item", "delete", "db", "--archive", "--archive=false"]);
    assert_eq!(passwords.asked(), ["include archive", "query", "include archive", "delete"]);
}

/// Every form 1Password's template page gives, in one template. It checks
/// what Passwords is asked for and what op prints: the rest as written,
/// and the values as they came. `--no-warning` takes no value, and
/// `--file-mode` counts only for a file. `op read` takes a default as
/// inject does.
#[test]
fn inject_fills_a_template_as_1passwords_pages_describe() {
    let dir = scratch();
    let dir = dir.path();
    // (A value holding a reference and variables goes in as it is.)
    let value = "k op://dev/app/password $HOME ${VAULT:-x}";
    let passwords = Passwords::start(dir, &[("op://prod/app/key", value)]);
    let template = r#"a: {{ op://${VAULT:-dev}/app/password }}
b: {{op://${EMPTY:-dev}/app/user}}
c: {{ op://${ STAGE }/app/key }}
d: op://$stage/db/password, op://dev/db/user?attribute=otp
e: "op://dev/svc/token"
f: xop://dev/app/password \op://dev/app/password
g: {{ "{{ op://dev/app/password }}" }} {{ "say \"hi\"" }}
h: {{ .Values.port }} $HOME ${PORT:-80} $2nd ${VAULT-dev}
i: {{ op://dev/app/${FIELD}}}
j: https://example.invalid/?user=op://dev/app/user&lang=en
k: op://dev/ssh/key?attribute=value&ssh-format=openssh
l: text {{ not closed
m: {{ op://dev/db/password }}
n: {{ op://dev/${ NOPE:-my app }/key }}
o: {{ "text
{{ op://dev/app/user }}
" }}
"#;
    std::fs::write(dir.join("in.tpl"), template).unwrap();
    let expected = format!(
        r#"a: [op://dev/app/password]
b: [op://dev/app/user]
c: {value}
d: [op://prod/db/password], [op://dev/db/user?attribute=otp]
e: "[op://dev/svc/token]"
f: xop://dev/app/password \op://dev/app/password
g: {{{{ op://dev/app/password }}}} say "hi"
h: {{{{ .Values.port }}}} $HOME ${{PORT:-80}} $2nd ${{VAULT-dev}}
i: [op://dev/app/password]
j: https://example.invalid/?user=[op://dev/app/user]&lang=en
k: [op://dev/ssh/key?attribute=value&ssh-format=openssh]
l: text {{{{ not closed
m: [op://dev/db/password]
n: [op://dev/my app /key]
o: {{{{ "text
[op://dev/app/user]
" }}}}
"#
    );
    let env = [("STAGE", "prod"), ("EMPTY", ""), ("FIELD", "password")];
    let output = op(&passwords, dir, &env, &["inject", "--no-warning", "-i", "in.tpl", "--file-mode", "bogus"], "");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        passwords.asked(),
        [
            "op://dev/app/password",
            "op://dev/app/user",
            "op://prod/app/key",
            "op://prod/db/password",
            "op://dev/db/user?attribute=otp",
            "op://dev/svc/token",
            "op://dev/app/password",
            "op://dev/app/user",
            "op://dev/ssh/key?attribute=value&ssh-format=openssh",
            "op://dev/db/password",
            "op://dev/my app /key",
            "op://dev/app/user"
        ]
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);

    let output = op(&passwords, dir, &[("VAULT", "")], &["read", "op://${VAULT:-dev}/app/password"], "");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(passwords.asked(), ["op://dev/app/password"]);
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "[op://dev/app/password]\n");
}

/// An attachment is read by its reference as a field is, a field of the same name first;
/// asked for as a file's content, it is the file or nothing. (Fault: a field titled with an
/// attachment's ID was read in its place, and imported as the attachment.)
#[test]
fn op_read_of_a_files_content_never_gives_a_field() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[("op://dev/db/here.pem", "a field"), ("op://dev/db/here.pem?attribute=content", "a field")]);
    let read = |reference: &str| op(&passwords, dir.path(), &[], &["read", "--no-newline", reference], "");
    assert_eq!(read("op://dev/files/here.pem").stdout, DOCUMENT.as_bytes(), "a file, where no field has its name");
    assert_eq!(read("op://dev/db/here.pem").stdout, b"a field", "a field, where one has the name");
    assert_eq!(read("op://dev/db/here.pem?attribute=content").stdout, DOCUMENT.as_bytes());
    let gone = read("op://dev/db/gone.pem?attribute=content");
    assert!(!gone.status.success() && gone.stdout.is_empty() && stderr(&gone).contains("no file of that name"), "{}", stderr(&gone));
}

/// `op read` of an attachment Passwords knows and doesn't have yet says so. A reference to
/// nothing is still said as before. (Fault: it said that no field had the attachment's name,
/// and a person looked for a mistake in the reference.)
#[test]
fn op_read_says_an_attachment_has_not_come_yet() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    for (name, says) in [("late.pem", "“late.pem” isn’t here yet"), ("none.pem", "no field of that name")] {
        let output = op(&passwords, dir.path(), &[], &["read", &format!("op://dev/files/{name}")], "");
        assert!(!output.status.success() && output.stdout.is_empty(), "{name}");
        assert!(stderr(&output).contains(says), "{name}: {}", stderr(&output));
    }
}

#[test]
fn document_get_needs_content_before_replacing_a_saved_copy() {
    let dir = scratch();
    let passwords = Passwords::start(dir.path(), &[]);
    let path = dir.path().join("saved");
    std::fs::write(&path, "previous copy").unwrap();
    let get = |name: &str| op(&passwords, dir.path(), &[], &["document", "get", name, "-f", "-o", "saved"], "");
    for name in ["incomplete", "wrong-type"] {
        let out = get(name);
        assert!(!out.status.success() && out.stdout.is_empty(), "{name}: {out:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"previous copy");
    }
    let out = get("empty");
    assert!(out.status.success(), "{out:?}");
    assert!(std::fs::read(&path).unwrap().is_empty());
}

/// What op can't do as asked stops it with an error that says why,
/// before Passwords is asked anything and before any file is touched:
/// - a variable a reference needs, in a template, an argument or an env
///   file, that isn't set and has no default, or whose name two
///   variables have in different cases;
/// - a file mode that is missing, not octal or above 0777;
/// - `-o` or `-i` with no file name;
/// - a file that is there already, without --force;
/// - a folder or a socket at the output's path, or a link to a socket,
///   with or without --force, and a folder's name (`missing/`) where
///   none is;
/// - a file in a folder that isn't there or that op can't make files
///   in, said before the question on a terminal, and a pipe op can't
///   write into;
/// - `--strict`, which Olo's op doesn't support yet.
///
/// A variable outside a reference is no error.
#[test]
fn what_op_cant_do_as_asked_stops_it_before_passwords_is_asked() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[]);
    let fails = |env: &[(&str, &str)], args: &[&str], input: &str, message: &str| {
        let output = op(&passwords, dir, env, args, input);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(stderr(&output).ends_with(&format!("{message}\n")), "{args:?}: {}", stderr(&output));
        assert!(output.stdout.is_empty(), "{args:?}");
    };

    fails(&[], &["inject"], "port: $PORT\nuser: {{ op://$NOPE/app/user }}\n", "op://$NOPE/app/user: NOPE is not set. Set it or add a default such as ${NOPE:-name}.");
    let twice = [("VAULT", "a"), ("vault", "b")];
    fails(&twice, &["read", "op://${Vault:-dev}/app/password"], "", "op://${Vault:-dev}/app/password: Vault matches more than one environment variable.");
    std::fs::write(dir.join("unset.env"), "KEY='op://dev/aws/Access Keys/access_key_id?attribute=$ATTR'\n").unwrap();
    let unset = "op://dev/aws/Access Keys/access_key_id?attribute=$ATTR: ATTR is not set. Set it or add a default such as ${ATTR:-name}.";
    fails(&[], &["run", "--env-file", "unset.env", "--", "/usr/bin/env"], "", unset);
    std::fs::write(dir.join("twice.env"), "MULTI=\"x\n$Vault\"\n").unwrap();
    fails(&twice, &["run", "--env-file", "twice.env", "--", "/usr/bin/env"], "", "twice.env: MULTI: Vault matches more than one environment variable.");

    std::fs::write(dir.join("in.tpl"), "user: {{ op://dev/app/user }}\n").unwrap();
    std::fs::write(dir.join("kept.env"), "keep").unwrap();
    let inject = ["inject", "-i", "in.tpl", "-o", "kept.env", "-f", "--file-mode"];
    fails(&[], &[&inject[..], &["bogus"][..]].concat(), "", "“bogus” isn’t a file mode (as 0600)");
    fails(&[], &[&inject[..], &["10000"][..]].concat(), "", "“10000” isn’t a file mode (as 0600)");
    fails(&[], &inject, "", "--file-mode needs a mode (as 0600)");
    fails(&[], &["read", "op://dev/app/user", "-o"], "", "--out-file needs a file name");
    fails(&[], &["inject", "-i", "in.tpl", "--out-file="], "", "--out-file needs a file name");
    fails(&[], &["inject", "-i"], "user: {{ op://dev/app/user }}\n", "--in-file needs a file name");
    fails(&[], &["read", "op://dev/app/user", "-o", "kept.env"], "", "kept.env already exists: use --force to replace it");
    fails(&[], &["inject", "--strict", "-i", "in.tpl", "-o", "kept.env"], "", "op inject: --strict is not supported yet.");
    assert_eq!(std::fs::read_to_string(dir.join("kept.env")).unwrap(), "keep");

    // A folder, with or without --force, by every command that writes one.
    std::fs::create_dir(dir.join("folder")).unwrap();
    for args in [
        &["read", "op://dev/app/user", "-o", "folder"][..],
        &["inject", "-i", "in.tpl", "-f", "-o", "folder"],
        &["inject", "-i", "in.tpl", "-o", "folder/"],
        &["document", "get", "notes", "-o", "folder"],
        &["item", "template", "get", "Login", "-f", "-o", "folder"],
    ] {
        fails(&[], args, "", &format!("{} is a folder", args[args.len() - 1]));
    }
    for args in [
        &["read", "op://dev/app/user", "-o", "missing/"][..],
        &["read", "op://dev/app/user", "-f", "-o", "missing/"],
        &["inject", "-i", "in.tpl", "-o", "missing/."],
        &["inject", "-i", "in.tpl", "-f", "-o", "missing/."],
    ] {
        fails(&[], args, "", &format!("{}: No such file or directory (os error 2)", args[args.len() - 1]));
    }
    // A socket, or a link to one, with or without --force.
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("socket")).unwrap();
    std::os::unix::fs::symlink("socket", dir.join("to-socket")).unwrap();
    for args in [
        &["read", "op://dev/app/user", "-o", "socket"][..],
        &["inject", "-i", "in.tpl", "-f", "-o", "socket"],
        &["read", "op://dev/app/user", "-o", "to-socket"],
        &["document", "get", "notes", "-f", "-o", "to-socket"],
    ] {
        fails(&[], args, "", &format!("{} is a socket", args[args.len() - 1]));
    }
    // A file in a folder that isn't there, or that op can't make files in
    // (root can, so that case is left to others). On a terminal, the file
    // there isn't offered for replacing first.
    fails(&[], &["read", "op://dev/app/user", "-o", "missing/out.txt"], "", "missing/out.txt: No such file or directory (os error 2)");
    /// A folder made writable again however the test ends, so that its
    /// scratch can be removed after a failure too.
    struct Unlock<'a>(&'a Path);
    impl Drop for Unlock<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let locked = dir.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("kept.env"), "keep").unwrap();
    let unlock = Unlock(&locked);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    // SAFETY: geteuid only reads the process's ids.
    if unsafe { libc::geteuid() } != 0 {
        fails(&[], &["document", "get", "notes", "-f", "-o", "locked/new.txt"], "", "locked/new.txt: Permission denied (os error 13)");
        let output = typing(&passwords, dir, &["inject", "-i", "in.tpl", "-o", "locked/kept.env"], "y\n");
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(&output).ends_with("locked/kept.env: Permission denied (os error 13)\n"), "{}", stderr(&output));
        assert!(!stderr(&output).contains("overwrite it?"), "{}", stderr(&output));
        // (Refused before it is opened, so no reader is needed.)
        let pipe = std::ffi::CString::new(dir.join("pipe").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o400) }, 0);
        fails(&[], &["read", "op://dev/app/user", "-o", "pipe"], "", "pipe: Permission denied (os error 13)");
    }
    drop(unlock);
    assert_eq!(std::fs::read_to_string(locked.join("kept.env")).unwrap(), "keep");

    assert_eq!(passwords.asked(), Vec::<String>::new());
}

/// An env file as 1Password's page describes it, run with and without
/// masking. A secret that holds `op://` and `$` bytes comes through as it
/// is, where its variable is used and where other lines use it, and is
/// masked in each. A quote that isn't closed leaves its line as written
/// and the lines after it as lines of their own, never read as its value.
/// A name with `@`, brackets, `:`, `+` or a `$` that isn't a variable is
/// asked whole, as it is from the environment, and so is
/// `op://dev/app/user:443`; one followed by a `{{ }}` block is a template,
/// and text after a block is kept. `export` may be followed by a tab, a
/// variable's own trailing spaces stay, and a CRLF line loses its `\r`.
#[test]
fn op_run_reads_env_files_as_1password_does_and_masks_what_it_put_in() {
    let dir = scratch();
    let dir = dir.path();
    let secret = "s3cret op://dev/app/password $STAGE";
    let passwords = Passwords::start(dir, &[("op://dev/db/password", secret)]);
    std::fs::write(
        dir.join(".env"),
        concat!(
            r#"# A comment
export PLAIN=plain value # a comment
QUOTED="kept # in quotes" # a comment
TRAILING="quoted" text
SINGLE='$STAGE stays'
SINGLE_REF='{{ op://$STAGE/app/password }}'
QUERY='op://dev/aws/Access Keys/access_key_id?attribute=${ATTR:-value}'
ESCAPED="\$STAGE stays, \"quoted\""
EXPANDED=${STAGE}-$stage-${NOPE:-fallback}
VAULT= # optional
REF=op://${VAULT:-dev}/app/password
HASH=#literal
MULTI="line one
line two"
DB_PASS=op://dev/db/password
URL=postgres://app:$DB_PASS@db/app
PAIR=op://dev/app/user:op://dev/db/password
TEMPLATE=key={{ op://${STAGE}/app/key }}
SPACES = "op://dev/aws/Access Keys/access_key_id"
EMAIL_Q="op://Personal/user@example.com/password"
PAREN_Q="op://Personal/My App (Prod)/password"
COLON_Q="op://Personal/App:Prod/password"
PLUS_Q="op://Personal/user+tag/password"
PRICE=op://Personal/Price $5/password
SUFFIX=op://dev/app/user {{ "suffix" }}
PADDED="x  "
COPIED=$PADDED
PORTED=op://dev/app/user:443
EXPLICIT={{ op://dev/app/user }}:443
LABEL="not closed
# $Vault is a comment, never read
OK=yes
"#,
            "export\tTABBED=tab\nCRLF=crlf \r\n",
        ),
    )
    .unwrap();
    let env = [("STAGE", "prod"), ("FROM_SHELL", "op://dev/shell/token"), ("VAULT", "a"), ("vault", "b")];
    let run = |masking: bool| {
        let mut args = vec!["run", "--env-file", ".env"];
        if !masking {
            args.push("--no-masking");
        }
        args.extend(["--", "/usr/bin/env", "-0"]);
        let output = op(&passwords, dir, &env, &args, "");
        assert!(output.status.success(), "{}", stderr(&output));
        let printed = String::from_utf8(output.stdout).unwrap();
        let vars: HashMap<String, String> = printed.split('\0').filter_map(|v| v.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        (printed, vars)
    };

    let (_, vars) = run(false);
    let asked = [
        "op://dev/shell/token",
        "op://prod/app/password",
        "op://dev/aws/Access Keys/access_key_id?attribute=value",
        "op://dev/app/password",
        "op://dev/db/password",
        "op://dev/db/password",
        "op://dev/app/user",
        "op://dev/db/password",
        "op://prod/app/key",
        "op://dev/aws/Access Keys/access_key_id",
        "op://Personal/user@example.com/password",
        "op://Personal/My App (Prod)/password",
        "op://Personal/App:Prod/password",
        "op://Personal/user+tag/password",
        "op://Personal/Price $5/password",
        "op://dev/app/user",
        "op://dev/app/user:443",
        "op://dev/app/user",
    ];
    assert_eq!(passwords.asked(), asked);
    let url = format!("postgres://app:{secret}@db/app");
    let pair = format!("[op://dev/app/user]:{secret}");
    for (key, value) in [
        ("PLAIN", "plain value"),
        ("QUOTED", "kept # in quotes"),
        ("TRAILING", "\"quoted\" text"),
        ("SINGLE", "$STAGE stays"),
        ("SINGLE_REF", "[op://prod/app/password]"),
        ("QUERY", "[op://dev/aws/Access Keys/access_key_id?attribute=value]"),
        ("ESCAPED", "$STAGE stays, \"quoted\""),
        ("EXPANDED", "prod-prod-fallback"),
        ("VAULT", ""),
        ("REF", "[op://dev/app/password]"),
        ("HASH", "#literal"),
        ("MULTI", "line one\nline two"),
        ("DB_PASS", secret),
        ("URL", url.as_str()),
        ("PAIR", pair.as_str()),
        ("TEMPLATE", "key=[op://prod/app/key]"),
        ("SPACES", "[op://dev/aws/Access Keys/access_key_id]"),
        ("EMAIL_Q", "[op://Personal/user@example.com/password]"),
        ("PAREN_Q", "[op://Personal/My App (Prod)/password]"),
        ("COLON_Q", "[op://Personal/App:Prod/password]"),
        ("PLUS_Q", "[op://Personal/user+tag/password]"),
        ("PRICE", "[op://Personal/Price $5/password]"),
        ("SUFFIX", "[op://dev/app/user] suffix"),
        ("PADDED", "x  "),
        ("COPIED", "x  "),
        ("PORTED", "[op://dev/app/user:443]"),
        ("EXPLICIT", "[op://dev/app/user]:443"),
        ("TABBED", "tab"),
        ("CRLF", "crlf"),
        ("LABEL", "\"not closed"),
        ("OK", "yes"),
        ("FROM_SHELL", "[op://dev/shell/token]"),
    ] {
        assert_eq!(vars.get(key).map(String::as_str), Some(value), "{key}");
    }

    let (printed, vars) = run(true);
    assert_eq!(passwords.asked(), asked);
    let concealed = "<concealed by 1Password>";
    assert_eq!(vars["DB_PASS"], concealed);
    assert_eq!(vars["URL"], format!("postgres://app:{concealed}@db/app"));
    assert_eq!(vars["PAIR"], format!("{concealed}:{concealed}"));
    assert!(!printed.contains("s3cret"), "{printed}");
}

/// The files op writes (inject and read with --out-file, document get).
/// Each has exactly the mode asked for, whether it is new, replaces a
/// wider one or replaces a link, and whatever its name's length.
/// `/dev/stdout` is op's output, as a file or a pipe, with nothing added.
/// A file made at a free name while Passwords answers is kept, and so is
/// one a document may replace only while it is empty and that gains
/// bytes meanwhile, and one put where a pipe was: op fails and leaves no
/// draft. --force is the control. On a terminal, op replaces a file only
/// when the person says yes (Enter, y): not on n, and not on an unknown
/// word followed by the end of input. `/dev/null` is written into with
/// or without --force. A write `/dev/full` refuses, as the file or as
/// op's standard output, fails with its path.
#[test]
fn op_writes_a_file_only_where_it_may() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[("op://dev/db/password", "s3cret")]);
    std::fs::write(dir.join("in.tpl"), "x: {{ op://dev/db/password }}\n").unwrap();
    let filled = "x: s3cret\n";
    let writes = |args: &[&str], file: &str, wanted: u32| {
        let output = op(&passwords, dir, &[], args, "");
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(mode(&dir.join(file)), wanted, "{args:?}");
        std::fs::read_to_string(dir.join(file)).unwrap()
    };
    let drafts = || std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.starts_with(".op-")).collect::<Vec<_>>();
    let refused = |output: &Output, message: &str| {
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(output).ends_with(&format!("{message}\n")), "{}", stderr(output));
        assert_eq!(drafts(), Vec::<String>::new());
    };

    // A new file, under a umask of 077; one in place of a file readable by
    // everyone; one whose name is 250 bytes long.
    assert_eq!(writes(&["inject", "-i", "in.tpl", "-o", "new.env", "--file-mode", "0640"], "new.env", 0o640), filled);
    std::fs::write(dir.join("over.env"), "old").unwrap();
    std::fs::set_permissions(dir.join("over.env"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(writes(&["inject", "-f", "-i", "in.tpl", "-o", "over.env"], "over.env", 0o600), filled);
    let long = format!("{}.env", "l".repeat(246));
    assert_eq!(writes(&["inject", "-i", "in.tpl", "-o", &long], &long, 0o600), filled);

    // A link: replaced, and the file it led to left alone.
    std::fs::write(dir.join("victim.txt"), "victim").unwrap();
    std::os::unix::fs::symlink("victim.txt", dir.join("link.txt")).unwrap();
    assert_eq!(writes(&["read", "op://dev/db/password", "-f", "-o", "link.txt"], "link.txt", 0o600), "s3cret");
    assert!(std::fs::symlink_metadata(dir.join("link.txt")).unwrap().is_file());
    assert_eq!(std::fs::read_to_string(dir.join("victim.txt")).unwrap(), "victim");

    // Standard output, by its name.
    for (args, stdout) in [
        (&["inject", "-i", "in.tpl", "-o", "/dev/stdout"][..], Stdout::File),
        (&["inject", "-f", "-i", "in.tpl", "-o", "/dev/stdout"], Stdout::File),
        (&["inject", "-i", "in.tpl", "-o", "/dev/stdout"], Stdout::Pipe),
        (&["read", "op://dev/db/password", "-o", "/dev/stdout"], Stdout::File),
    ] {
        let output = op_to(&passwords, dir, &[], args, Stdin::Text(""), stdout);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        let wanted = if args[0] == "read" { "s3cret" } else { filled };
        assert_eq!(String::from_utf8(output.stdout).unwrap(), wanted, "{args:?}");
    }
    // Another device, with or without --force: written into, as nothing
    // there is replaced.
    for args in [&["read", "op://dev/db/password", "-o", "/dev/null"][..], &["inject", "-i", "in.tpl", "-o", "/dev/null"], &["inject", "-f", "-i", "in.tpl", "-o", "/dev/null"]] {
        let output = op(&passwords, dir, &[], args, "");
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }
    for (out, stdout) in [("/dev/full", Stdout::File), ("/dev/stdout", Stdout::Full)] {
        let output = op_to(&passwords, dir, &[], &["read", "op://dev/db/password", "-o", out], Stdin::Text(""), stdout);
        assert_eq!(output.status.code(), Some(1), "{out}");
        assert!(stderr(&output).ends_with(&format!("{out}: No space left on device (os error 28)\n")), "{out}: {}", stderr(&output));
    }
    passwords.asked();

    // A file made at a free name while Passwords answers.
    let theirs = |name: &'static str, bytes: &'static str| move || std::fs::write(dir.join(name), bytes).unwrap();
    let output = passwords.holding(dir, &["inject", "-i", "in.tpl", "-o", "result.env"], theirs("result.env", "theirs"));
    refused(&output, "result.env already exists: use --force to replace it");
    assert_eq!(std::fs::read_to_string(dir.join("result.env")).unwrap(), "theirs");
    std::fs::remove_file(dir.join("result.env")).unwrap();
    let output = passwords.holding(dir, &["inject", "-f", "-i", "in.tpl", "-o", "result.env"], theirs("result.env", "theirs"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(dir.join("result.env")).unwrap(), filled);

    // The question on a terminal, before Passwords is asked.
    let question = "File asked.env already exists, overwrite it? [Y/n] ";
    for (typed, replaced, questions) in [("maybe\n\x04", false, 2), ("n\n", false, 1), ("\n", true, 1), ("y\n", true, 1)] {
        std::fs::write(dir.join("asked.env"), "keep").unwrap();
        let output = typing(&passwords, dir, &["inject", "-i", "in.tpl", "-o", "asked.env"], typed);
        assert_eq!(stderr(&output).matches(question).count(), questions, "{typed:?}: {}", stderr(&output));
        assert_eq!(output.status.success(), replaced, "{typed:?}: {}", stderr(&output));
        if !replaced {
            assert!(stderr(&output).ends_with("not replaced\n"), "{typed:?}: {}", stderr(&output));
        }
        assert_eq!(std::fs::read_to_string(dir.join("asked.env")).unwrap(), if replaced { filled } else { "keep" }, "{typed:?}");
    }

    // A document: over an empty file, not over one with bytes in it, and
    // not over an empty one that gains bytes while Passwords answers.
    // Where the file system can't swap two names in one step, op replaces
    // no file without --force, an empty one included, and leaves it.
    let not_empty = "doc.txt already exists and isn’t empty: the document isn’t saved over it (--force does)";
    let exchanges = exchanges(dir);
    let unsafe_here = "doc.txt can’t be replaced safely on this file system: use --force to replace it anyway";
    std::fs::write(dir.join("doc.txt"), "").unwrap();
    if exchanges {
        assert_eq!(writes(&["document", "get", "notes", "-o", "doc.txt"], "doc.txt", 0o600), DOCUMENT);
    } else {
        refused(&op(&passwords, dir, &[], &["document", "get", "notes", "-o", "doc.txt"], ""), unsafe_here);
        assert_eq!(std::fs::read_to_string(dir.join("doc.txt")).unwrap(), "");
        std::fs::write(dir.join("doc.txt"), "theirs").unwrap();
    }
    refused(&op(&passwords, dir, &[], &["document", "get", "notes", "-o", "doc.txt"], ""), not_empty);
    std::fs::write(dir.join("doc.txt"), "").unwrap();
    refused(&passwords.holding(dir, &["document", "get", "notes", "-o", "doc.txt"], theirs("doc.txt", "theirs")), if exchanges { not_empty } else { unsafe_here });
    assert_eq!(std::fs::read_to_string(dir.join("doc.txt")).unwrap(), "theirs");
    let output = passwords.holding(dir, &["document", "get", "notes", "-f", "-o", "doc.txt"], theirs("doc.txt", "theirs again"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(dir.join("doc.txt")).unwrap(), DOCUMENT);

    // A pipe where the document goes, and a file in its place by the time
    // Passwords answers.
    let fifo = std::ffi::CString::new(dir.join("doc.fifo").into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
    let swap = || {
        std::fs::remove_file(dir.join("doc.fifo")).unwrap();
        std::fs::write(dir.join("doc.fifo"), "theirs").unwrap();
    };
    refused(&passwords.holding(dir, &["document", "get", "notes", "-o", "doc.fifo"], swap), "doc.fifo changed while Passwords answered: nothing was written to it");
    assert_eq!(std::fs::read_to_string(dir.join("doc.fifo")).unwrap(), "theirs");

    let documents = ["document notes"; 4];
    assert_eq!(passwords.asked(), [&["op://dev/db/password"; 4][..], &documents[..]].concat());
}

/// Every answer op prints reaches its reader whole, or op says why. On a
/// full disk an answer of any length, a short one without a newline
/// too, is an [ERROR] naming standard output as it was given, and 1:
/// never 0 with nothing written, nor a crash report. When the reader has
/// gone, op ends quietly with 141 (SIGPIPE's), as a program whose output
/// was cut off does. To a file, each answer is there, and a table's
/// columns line up with no spaces at a row's end.
#[test]
fn op_reports_a_failed_write_to_its_output_and_ends_quietly_on_a_closed_one() {
    let dir = scratch();
    let dir = dir.path();
    let big = "x".repeat(1 << 20);
    let passwords = Passwords::start(dir, &[("op://dev/db/password", "s3cret"), ("op://dev/big/password", &big)]);
    std::fs::write(dir.join("in.tpl"), "pass={{ op://dev/db/password }}").unwrap();
    let commands: [&[&str]; 20] = [
        &["--version"],
        &["--help"],
        &["read", "op://dev/db/password"],
        &["read", "-n", "op://dev/db/password"],
        &["read", "op://dev/big/password"],
        &["read", "op://dev/db/password", "-o", "/dev/stdout"],
        &["read", "-n", "op://dev/db/password", "-o", "/dev/fd/1"],
        &["inject", "-i", "in.tpl"],
        &["document", "get", "notes"],
        &["document", "list"],
        &["item", "list"],
        &["item", "list", "--format", "json"],
        &["item", "get", "db"],
        &["item", "get", "db", "--fields", "username"],
        &["item", "get", "db", "--otp"],
        &["item", "template", "get", "Login"],
        &["vault", "list"],
        &["vault", "get", "dev"],
        &["whoami"],
        &["account", "list"],
    ];
    let mut wrong = Vec::new();
    for args in commands {
        let named = args.iter().position(|a| *a == "-o").map_or("/dev/stdout", |o| args[o + 1]);
        let whole = op(&passwords, dir, &[], args, "");
        let full = op_to(&passwords, dir, &[], args, Stdin::Text(""), Stdout::Full);
        let closed = op_to(&passwords, dir, &[], args, Stdin::Text(""), Stdout::Closed);
        if !whole.status.success() || whole.stdout.is_empty() {
            wrong.push(format!("{args:?} to a file: {}, {} bytes, {}", whole.status, whole.stdout.len(), stderr(&whole)));
        }
        if full.status.code() != Some(1) || !stderr(&full).ends_with(&format!(" {named}: No space left on device (os error 28)\n")) {
            wrong.push(format!("{args:?} to /dev/full: {}, {:?}", full.status, stderr(&full)));
        }
        if closed.status.code() != Some(141) || !closed.stderr.is_empty() {
            wrong.push(format!("{args:?} to a closed pipe: {}, {:?}", closed.status, stderr(&closed)));
        }
        if reports(dir) > 0 {
            wrong.push(format!("{args:?}: {} crash reports", reports(dir)));
            std::fs::remove_dir_all(dir.join("state/olo/crashes")).unwrap();
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let output = op(&passwords, dir, &[], &["read", "-n", "op://dev/db/password"], "");
    assert_eq!(output.stdout, b"s3cret");
    let output = op(&passwords, dir, &[], &["read", "op://dev/big/password"], "");
    assert_eq!(output.stdout, format!("{big}\n").as_bytes());
    let output = op(&passwords, dir, &[], &["vault", "list"], "");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ID           NAME\nv1           dev\nvault-two    Private Docs\nv3\n");
}

/// `op run` writes the command's masked output itself. When the reader
/// has gone, the command meets a closed output, as it would writing
/// there itself, and ends: op doesn't read it on forever, and ends with
/// a quiet 141. When the disk is full, op says the output was lost and
/// ends with 1, never 0 or a quiet 141, though the closed pipe ended a
/// command still writing. A command that fails on its own keeps its
/// status, and a full disk is still said. None files a crash report. To
/// a file, the output is there, masked.
#[test]
fn op_run_ends_when_its_masked_output_is_cut_off_and_says_when_it_was_lost() {
    let dir = scratch();
    let dir = dir.path();
    let passwords = Passwords::start(dir, &[("op://dev/db/password", "s3cret")]);
    let env = [("SECRET", "op://dev/db/password")];
    let endless = ["run", "--", "/bin/sh", "-c", "while :; do echo \"$SECRET\"; done"];
    let once = ["run", "--", "/bin/sh", "-c", "echo \"$SECRET\""];
    let failing = ["run", "--", "/bin/sh", "-c", "echo \"$SECRET\"; exit 7"];
    let full = " /dev/stdout: No space left on device (os error 28)\n";
    for (args, stdout, code, said) in [
        (&endless, Stdout::Closed, 141, ""),
        (&endless, Stdout::Full, 1, full),
        (&once, Stdout::Closed, 141, ""),
        (&once, Stdout::Full, 1, full),
        (&failing, Stdout::Closed, 7, ""),
        (&failing, Stdout::Full, 7, full),
    ] {
        let output = op_to(&passwords, dir, &env, args, Stdin::Text(""), stdout);
        let case = format!("{:?} to {}", args[4], if matches!(stdout, Stdout::Full) { "/dev/full" } else { "a closed pipe" });
        let told = stderr(&output);
        assert_eq!((output.status.code(), output.status.signal()), (Some(code), None), "{case}: {told}");
        if said.is_empty() {
            assert_eq!(told, "", "{case}");
        } else {
            assert!(told.ends_with(said), "{case}: {told}");
        }
    }
    let output = op(&passwords, dir, &env, &once, "");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "<concealed by 1Password>\n");
    assert_eq!(reports(dir), 0);
}
