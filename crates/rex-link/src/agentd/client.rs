//! The asking side of the agents service: what `olo agent …` runs on a
//! host, and what the Olo desktop runs there to follow it. It finds
//! the service's socket (starting the service where none answers),
//! sends one request and prints the answer as the command's own output
//! and status. A reference with a host name goes through the connected
//! desktop so that only that host can receive it.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) mod bridge;

use olo_rex_link::agents::AgentTell;
use olo_rex_link::agents::wire::{PROTO, Paths, Request, Response, WATCH_HELLO_WITHIN, WATCH_RECEIVED, WATCH_RELAY, WATCH_REPLY_MAX, WATCH_REQUEST_MAX, WatchDelivery, server_socket};
use serde_json::{Value, json};

const USAGE: &str = "usage: olo agent <start|run|list|status|read|watch|send|tell|targets|approve|mind|escalate|stop|prune|focus> [ARGS…]\n\nList connected hosts, sessions and agent references with olo agent targets [--json].\nUse Copy Reference on the agent’s pane in Olo Rex Client, or use block:ID on this server.\n  olo agent tell 'rex-agent://HOST/block:ID?name=NAME' \"TEXT\"   (or --file PATH; --wait SECS; --json)";

/// 69: what can't be done from here (no Rex server, no service); 75:
/// try again (the service ended while it answered).
const UNAVAILABLE: i32 = 69;
const AGAIN: i32 = 75;

fn uid() -> u32 {
    // SAFETY: no arguments, no failure.
    unsafe { libc::geteuid() }
}

pub fn run(mut args: Vec<String>) -> i32 {
    // (`--server PATH`: another Rex server than the account's own; Olo's tests.)
    let mut server: Option<PathBuf> = None;
    if args.first().is_some_and(|a| a == "--server") && args.len() >= 2 {
        server = Some(PathBuf::from(args[1].strip_prefix("unix://").unwrap_or(&args[1])));
        args.drain(..2);
    }
    let Some(sub) = args.first().cloned() else {
        eprintln!("{USAGE}");
        return 2;
    };
    let rest = args.split_off(1);
    match sub.as_str() {
        // (What this build's service speaks: asked by `olo` before it relies on one.)
        "--protocol" | "protocol" => {
            if rest.first().is_some_and(|s| s == "tell") {
                println!("routed-tell");
            } else if rest.first().is_some_and(|s| s == WATCH_RELAY) {
                println!("{WATCH_RELAY}");
            } else {
                println!("{PROTO}");
            }
            return 0;
        }
        "-h" | "--help" | "help" => {
            println!(
                "{USAGE}\n\n{}\n\n{RUN_USAGE}\n\nolo agent watch … --follow: a watch that goes on: each thing as it comes, a line each (its message under it), until it is stopped.",
                olo_rex_link::agents::start_usage()
            );
            return 0;
        }
        // (The same asked by hand, as before there was a service.)
        "inspect" | "trust" => return crate::agent::run(std::iter::once(sub).chain(rest).collect()),
        _ => {}
    }
    let home = crate::procs::home();
    let Some(server) = server.or_else(|| server_socket(&home, uid())) else {
        eprintln!("olo agent: no Rex server is running for this account here");
        return UNAVAILABLE;
    };
    let paths = Paths::of(&server, &home, uid());
    match sub.as_str() {
        "serve" => {
            // (Before any thread of the runtime's is there: what tells it
            // to end is read with who sent it, `service::end_signals`.)
            let signals = super::service::end_signals();
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("olo agents: {e}");
                    return 1;
                }
            };
            let exit = runtime.block_on(super::service::serve(server, paths, signals));
            // Drop the Tokio runtime BEFORE releasing the service lock and
            // handover pipe so no background task can touch disk after the
            // successor wakes on EOF.
            drop(runtime);
            let code = exit.code;
            drop(exit);
            code
        }
        // (`--escalations`: each escalation too, a line of its own beside the
        // frames, `wire::Told`. A helper of before passes the word over.)
        "follow" => follow(&server, &paths, rest.iter().any(|a| a == "--escalations"), rest.iter().any(|a| a == "--tabs")),
        "request" if rest == [WATCH_RELAY] => {
            // Use unbuffered descriptors. Each wait on the desktop
            // has its own deadline, including a partial receipt line.
            let (Ok(input), Ok(output)) = (std::io::stdin().as_fd().try_clone_to_owned(), std::io::stdout().as_fd().try_clone_to_owned()) else { return UNAVAILABLE };
            let result = watch_proxy(std::fs::File::from(input), std::fs::File::from(output), |req| ask_held(&server, &paths, req, false));
            if result.is_some() { 0 } else { UNAVAILABLE }
        }
        "request" => plain_request(std::io::stdin().lock(), std::io::stdout().lock(), |req| ask_held(&server, &paths, req, retriable(&req.op))),
        "adopt" => {
            let mut text = String::new();
            let _ = std::io::stdin().read_to_string(&mut text);
            let Ok(obj) = serde_json::from_str::<Value>(text.trim()) else {
                eprintln!("olo agent adopt: malformed JSON input");
                return 2;
            };
            let env = |name: &str| std::env::var(name).unwrap_or_default();
            let req = Request { proto: PROTO, op: "adopt".into(), obj: Some(obj), block: env("REX_BLOCK"), session: env("REX_SESSION"), ..Default::default() };
            print_answer(ask(&server, &paths, &req, true))
        }
        "ping" | "retire" => {
            // (Never starts one: says whether one is there.)
            let env = |name: &str| std::env::var(name).unwrap_or_default();
            let req = Request { proto: PROTO, op: sub.clone(), args: rest.clone(), block: env("REX_BLOCK"), session: env("REX_SESSION"), ..Default::default() };
            let asked = UnixStream::connect(&paths.socket).map(|stream| match exchange(stream, &req) {
                Asked::Held(answer, receipt) => {
                    receipt.give();
                    Asked::Answer(answer)
                }
                other => other,
            });
            match asked {
                // (A service that is held says why it stays.)
                Ok(Asked::Answer(answer)) if !answer.ok => print_answer(answer),
                Ok(Asked::Answer(answer)) => {
                    println!("{}", answer.data);
                    0
                }
                _ => {
                    eprintln!("olo agent: no agents service is running");
                    1
                }
            }
        }
        "mind-send" => {
            // Restricted send entry point invoked by a minder's `mind` script:
            // never expands `--file`, never runs `--wait` / `--out`, and allows
            // only plain text, `--enter`, `--paste`, `--json`, and chooser nav keys.
            if let Err((msg, code)) = validate_mind_send_args(&rest) {
                eprintln!("olo agent send: {msg}");
                return code;
            }
            let env = |name: &str| std::env::var(name).unwrap_or_default();
            let cwd = Some(env("PWD")).filter(|p| p.starts_with('/')).or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string())).unwrap_or_default();
            let req =
                Request { proto: PROTO, op: "send".into(), args: rest, obj: None, cwd, block: env("REX_BLOCK"), session: env("REX_SESSION"), inherit: inherited(), caps: caps(), ..Default::default() };
            print_answer(ask(&server, &paths, &req, false))
        }
        _ => {
            // (`send --all-errored` takes a message and nothing made into
            // one on the way: no file is opened for it, a FIFO least of all.)
            let bulk = sub == "send" && rest.first().is_some_and(|a| a == "--all-errored");
            let args = match if bulk { Ok(rest) } else { with_files(&sub, rest) } {
                Ok(args) => args,
                Err(e) => {
                    eprintln!("olo agent {sub}: {e}");
                    return e.1;
                }
            };
            let env = |name: &str| std::env::var(name).unwrap_or_default();
            let cwd = Some(env("PWD")).filter(|p| p.starts_with('/')).or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string())).unwrap_or_default();
            let req = Request { proto: PROTO, op: sub.clone(), args, obj: None, cwd, block: env("REX_BLOCK"), session: env("REX_SESSION"), inherit: inherited(), caps: caps(), ..Default::default() };
            if sub == "targets" {
                if !req.args.is_empty() && !matches!(req.args.as_slice(), [flag] if flag == "--json") {
                    return print_answer(Response::err("targets", "usage: olo agent targets [--json]", 2));
                }
                return print_answer(bridge::perform(&server, &req, "olo.targets", json!({"json": !req.args.is_empty()})));
            }
            if matches!(sub.as_str(), "tell" | "message") {
                let message = match AgentTell::parse(&req.args) {
                    Ok(message) => message,
                    Err(why) => return print_answer(Response::err("tell", why, 2)),
                };
                if message.target.host.is_some() {
                    return print_answer(bridge::perform(&server, &req, "olo.tell", json!(message)));
                }
            }
            // Two commands are several askings, made here: one agent for
            // one prompt, start to finish; and a watch that goes on.
            let asked = |op: &str, args: Vec<String>| ask(&server, &paths, &Request { op: op.to_owned(), args, ..req.clone() }, retriable(op));
            let asked_watch = |args: Vec<String>, standing_after: Option<u64>| ask_held(&server, &paths, &Request { op: "watch".to_owned(), args, standing_after, ..req.clone() }, true);
            // (The one wait for a turn's end, under a watcher of its own:
            // never the tab's, which a `watch --follow` beside it keeps.)
            let turn_watcher = turn_watcher_label();
            // (Its label in its arguments too, `--watcher`, as a service of the
            // build before reads it: one held at that build keeps the wait
            // apart from the tab's watcher all the same. Astra, round 1.)
            let asked_turn_watch = |args: Vec<String>, standing_after: Option<u64>| turn_watch(&|r: &Request| ask(&server, &paths, r, true), &req, args, standing_after, &turn_watcher);
            let asked_send_wait = |args: Vec<String>| ask(&server, &paths, &Request { op: "send".to_owned(), args, wait: true, ..req.clone() }, false);
            let has_wait_flag = req.args.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--wait");
            match sub.as_str() {
                "run" => {
                    let run_op = |op: &str, args, obj| ask(&server, &paths, &Request { op: op.to_owned(), args, obj, ..req.clone() }, retriable(op));
                    one_shot(req.args.clone(), &run_op, &asked_turn_watch)
                }
                "send" if !bulk && has_wait_flag => send_and_wait(req.args.clone(), &asked_send_wait, &asked, &asked_turn_watch),
                "watch" | "wait" if req.args.iter().any(|a| a == "--follow") => follow_watch(req.args.clone(), &asked, &asked_watch),
                _ => {
                    let (answer, receipt) = ask_held(&server, &paths, &req, retriable(&sub));
                    print_held(answer, receipt)
                }
            }
        }
    }
}

pub const RUN_USAGE: &str = "usage: olo agent run <claude|codex|agy> --model MODEL --effort EFFORT (--prompt TEXT | --prompt-file FILE) [--name NAME] [--out FILE] [--keep-tab] [--timeout SECS] [--json] [what `olo agent start` takes: --cwd, --trust, --env, --minder … --rules …]\n\nStarts one agent, waits for its reply, prints it and writes it to --out if requested. The tab stays open for a running job, a question, an approval, a timeout or --keep-tab. If Rex cannot verify that the same tab is ready to close, it leaves it open.\nExit codes: 0 for a reply, 1 for failure or no reply, 3 for a question or approval and 124 for a timeout.";

/// What every asker of this build understands of the service's answers
/// (`Request::caps`).
fn caps() -> Vec<String> {
    vec![olo_rex_link::agents::wire::CAP_STANDING.to_owned(), olo_rex_link::agents::wire::CAP_RECEIPT.to_owned()]
}

/// A turn's one wait (`send --wait`, `run`), asked under its own label:
/// `--watcher LABEL` in its arguments, as a service of the build before
/// reads it, and `Request::watcher`. A service from before watcher labels
/// refuses the option ("unknown watch option `--watcher`"): this read-only
/// watch, and it alone, is asked again without it; the start or the send
/// before it is never asked again (Astra, round 2: the wait failed after
/// its child had been given its message).
fn turn_watch(ask: &dyn Fn(&Request) -> Response, base: &Request, args: Vec<String>, standing_after: Option<u64>, label: &str) -> Response {
    let asked = |args: Vec<String>| Request { op: "watch".to_owned(), args, standing_after, watcher: Some(label.to_owned()), ..base.clone() };
    let mut labelled = args.clone();
    if !labelled.iter().any(|a| a == "--watcher" || a.starts_with("--watcher=")) {
        labelled.extend(["--watcher".to_owned(), label.to_owned()]);
    }
    let answer = ask(&asked(labelled));
    if !answer.ok && answer.code == 2 && answer.stderr.contains("unknown watch option `--watcher`") {
        return ask(&asked(args));
    }
    answer
}

/// The watcher a `send --wait` or a `run` waits for its turn's end as
/// (`Request::watcher`): its own for as long as it waits (this process,
/// and when it began), a valid `--watcher` label.
fn turn_watcher_label() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    format!("turn-{}-{nanos:x}", std::process::id())
}

/// `olo agent run …`: one agent for one prompt, start to finish (the
/// ShiftUp lead's item 36, 2026-11-27: "One command for a one-shot
/// agent … starts it, returns when the prompt's own turn has ended (or
/// it exited or failed), prints its whole last message (and writes it
/// to `--out`), and stops the tab unless told to keep it; non-zero when
/// the turn did not end as a turn (error, exit, a question left
/// standing: said which)". Every reading of theirs is an agent started
/// for it: a start, a wait loop, a read and a stop of their own.)
///
/// Several askings of the service, made by this command: `start`, a
/// `watch` of that one child from the start's cursor until a rest that
/// answers the start (`answers`: the prompt's own turn's end and no
/// rest before it), then `stop`. From a parent's shell it is a
/// background command that ends when the reading is in.
/// Waits for the end of the turn that answers what a child was given
/// at `given` (a start's cursor, a send's), or for what comes in its
/// place: how it ended ("done", "unanswered", "question", "approval",
/// "error", "exit", "timeout"), the event that said so, and the cursor
/// to watch on from. `its_own`: the turn is one the giving began (the
/// child was at rest), so its end is the rest whose `answers` is
/// `given`, and a rest that answers anything else is the child never
/// having taken it up; otherwise (a message sent into a turn already
/// going) it is that turn's, and the next rest is its end.
fn turn_end(id: &str, given: u64, its_own: bool, until: Option<Instant>, asked_watch: &dyn Fn(Vec<String>, Option<u64>) -> Response) -> Result<(&'static str, Value, u64), Box<Response>> {
    let mut cursor = given;
    let mut standing_after = Some(given);
    loop {
        let wait = match until {
            Some(until) if Instant::now() >= until => return Ok(("timeout", Value::Null, cursor)),
            Some(until) => until.saturating_duration_since(Instant::now()).as_secs().clamp(1, 90),
            None => 90,
        };
        // Exclude pre-send standing prompts at or before `standing_after` (e.g. a
        // chooser that `send ID --enter --wait` just answered) while still
        // catching any prompt raised strictly after it even across ring eviction,
        // rebasing on `"reset"` and staying wire-compatible with `PROTO == 1`.
        let told = asked_watch(
            vec![id.to_owned(), "--since".into(), cursor.to_string(), "--on".into(), "question,approval,idle,done,error,exit".into(), "--timeout".into(), wait.to_string(), "--json".into()],
            standing_after,
        );
        if let Some(c) = told.data["cursor"].as_u64() {
            cursor = c;
        }
        if !told.ok {
            // (Its time up with nothing to say: asked again. Anything else is said.)
            if told.code == 124 {
                continue;
            }
            return Err(Box::new(told));
        }
        if told.data["event"].as_str() == Some("reset") {
            standing_after = Some(cursor);
            continue;
        }
        let ev = told.data;
        match ev["state"].as_str().unwrap_or_default() {
            "idle" | "done" if !its_own || ev["answers"].as_u64() == Some(given) => return Ok(("done", ev, cursor)),
            // (At rest without having taken up what it was given: said as that.)
            "idle" | "done" => return Ok(("unanswered", ev, cursor)),
            "waiting_question" => return Ok(("question", ev, cursor)),
            "waiting_approval" => return Ok(("approval", ev, cursor)),
            "error" => return Ok(("error", ev, cursor)),
            "exited" => return Ok(("exit", ev, cursor)),
            _ => {}
        }
    }
}

/// `olo agent send NAME "…" --enter --wait`: a message sent to a child
/// that stands, and its answer waited for (the ShiftUp lead's item 43,
/// 2026-11-27: "returns when the turn that answers that message has
/// ended and prints its whole last message … non-zero as `run` is when
/// it stands on a question or the time passes. Then asking a standing
/// agent is one line that prints its answer"). `send`, then a `watch`
/// of that child from the send's cursor until the rest that ends the
/// message's turn; the child is left as it is. Its own options, beside
/// `send`'s: `--wait`, `--timeout SECS`, `--out FILE`, `--json`.
fn send_and_wait(args: Vec<String>, send_wait: &dyn Fn(Vec<String>) -> Response, asked: &dyn Fn(&str, Vec<String>) -> Response, asked_watch: &dyn Fn(Vec<String>, Option<u64>) -> Response) -> i32 {
    let fail = |msg: &str, code: i32| {
        eprintln!("olo agent send: {msg}");
        code
    };
    let (mut out, mut as_json, mut timeout) = (None::<String>, false, None::<u64>);
    let mut send = Vec::with_capacity(args.len() + 1);
    let mut after_sep = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--" => {
                after_sep.push(arg);
                after_sep.extend(it.by_ref());
            }
            "--wait" => {}
            "--json" => as_json = true,
            "--out" => match it.next() {
                Some(path) => out = Some(path),
                None => return fail("--out requires a file path", 2),
            },
            "--timeout" => match it.next().and_then(|s| s.trim_end_matches('s').parse().ok()) {
                Some(secs) => timeout = Some(secs),
                None => return fail("--timeout requires a number of seconds", 2),
            },
            a if a.starts_with("--out=") => out = Some(a["--out=".len()..].to_owned()),
            _ => send.push(arg),
        }
    }
    // (A message that isn't submitted begins no turn to wait for.)
    if !send.iter().any(|a| a == "--enter") {
        return fail("--wait waits for the turn the message begins: send it with --enter", 2);
    }
    // Signal `--wait` via optional `Request::wait` rather than `req.args` so
    // earlier `PROTO == 1` services (which ignore unknown JSON fields) stay
    // wire-compatible while current services still refuse `--wait` from minders.
    send.push("--json".to_owned());
    send.extend(after_sep);
    let sent = send_wait(send);
    if !sent.ok {
        return print_answer(sent);
    }
    if sent.data["delivered"] == false {
        if as_json {
            println!("{}", sent.stdout.trim());
        } else {
            eprintln!("olo agent send: message was typed into the field and not seen to be taken: look at it before retrying");
        }
        return 1;
    }
    let id = sent.data["id"].as_str().unwrap_or_default().to_owned();
    let name = sent.data["name"].as_str().unwrap_or(&id).to_owned();
    let given = sent.data["cursor"].as_u64().unwrap_or(0);
    // (A service from before it said so: taken as a turn of its own.)
    let its_own = sent.data["began_turn"].as_bool().unwrap_or(true);
    let until = timeout.map(|secs| Instant::now() + Duration::from_secs(secs));
    let (how, event, cursor) = match turn_end(&id, given, its_own, until, asked_watch) {
        Ok(ended) => ended,
        Err(failed) => return print_answer(*failed),
    };
    let status = asked("status", vec![id.clone(), "--json".into()]).data;
    let last = event["last_message"].as_str().or(status["last_message"].as_str()).map(str::to_owned);
    let how = if how == "done" && last.as_deref().is_none_or(|m| m.trim().is_empty()) { "silent" } else { how };
    if let (Some(path), Some(text), "done") = (&out, &last, how) {
        let dest = Path::new(path);
        let tmp = dest.with_extension(format!("olo-tmp-{}", std::process::id()));
        let written = dest.parent().filter(|d| !d.as_os_str().is_empty()).map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&tmp, text)).and_then(|()| std::fs::rename(&tmp, dest));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            eprintln!("olo agent send: couldn't write {path}: {e}");
        }
    }
    let (code, said) = match how {
        "done" => (0, String::new()),
        "unanswered" => (1, format!("`{name}` came to rest without taking the message up")),
        "silent" => (1, format!("`{name}` came to rest with no message of its own to give")),
        "question" => (3, format!("`{name}` stands on a question (`olo agent send {name} …`, or look): {}", event["summary"].as_str().unwrap_or_default())),
        "approval" => (3, format!("`{name}` asks leave (`olo agent approve {name} --once|--no`): {}", event["approval"]["command"].as_str().or(event["summary"].as_str()).unwrap_or_default())),
        "error" => (1, format!("`{name}` failed: {}", event["error"].as_str().or(event["summary"].as_str()).unwrap_or_default())),
        "exit" => (1, format!("`{name}` exited before its turn ended ({})", event["summary"].as_str().unwrap_or("exited"))),
        _ => (124, format!("`{name}` had not ended its turn after {} s", timeout.unwrap_or(0))),
    };
    if as_json {
        let payload = json!({
            "ok": code == 0, "ended_as": how, "id": id, "name": name, "last_message": last, "answers": event["answers"], "delivered": sent.data["delivered"],
            "cli_session_id": status["cli_session_id"], "transcript_path": status["transcript_path"], "out": out.filter(|_| how == "done"), "cursor": cursor,
        });
        println!("{payload}");
    } else if let (Some(text), "done") = (&last, how) {
        println!("{}", text.trim_end());
    }
    let _ = std::io::stdout().flush();
    if code != 0 {
        eprintln!("olo agent send: {said}");
    }
    code
}

fn one_shot(args: Vec<String>, asked: &dyn Fn(&str, Vec<String>, Option<Value>) -> Response, asked_watch: &dyn Fn(Vec<String>, Option<u64>) -> Response) -> i32 {
    let fail = |msg: &str, code: i32| {
        eprintln!("olo agent run: {msg}");
        code
    };
    // What is this command's own, taken out; the rest is `start`'s.
    let (mut out, mut keep, mut as_json, mut timeout) = (None::<String>, false, false, None::<u64>);
    let mut start = Vec::with_capacity(args.len() + 1);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--" => {
                start.push(arg);
                start.extend(it.by_ref());
            }
            "--out" => match it.next() {
                Some(path) => out = Some(path),
                None => return fail("--out requires a file path", 2),
            },
            "--timeout" => match it.next().and_then(|s| s.parse().ok()) {
                Some(secs) => timeout = Some(secs),
                None => return fail("--timeout requires a number of seconds", 2),
            },
            "--keep-tab" => keep = true,
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("{RUN_USAGE}");
                return 0;
            }
            a if a.starts_with("--out=") => out = Some(a["--out=".len()..].to_owned()),
            _ => start.push(arg),
        }
    }
    if !start.iter().any(|a| a == "--prompt" || a == "-p") {
        return fail(&format!("a prompt is what it runs: --prompt TEXT or --prompt-file FILE\n{RUN_USAGE}"), 2);
    }
    start.push("--json".to_owned());
    let started = asked("start", start, None);
    if !started.ok {
        return print_answer(started);
    }
    let id = started.data["id"].as_str().unwrap_or_default().to_owned();
    let name = started.data["name"].as_str().unwrap_or(&id).to_owned();
    let given = started.data["cursor"].as_u64().unwrap_or(0);
    let until = timeout.map(|secs| Instant::now() + Duration::from_secs(secs));

    // Its prompt's own turn's end, or what came in its place.
    let (mut how, mut event, cursor) = match turn_end(&id, given, true, until, asked_watch) {
        Ok(ended) => ended,
        Err(failed) => return print_answer(*failed),
    };

    // A name can resolve to a different tab by the time the reply arrives.
    // Never borrow that tab's message or send it a stop.
    let same_tab = |row: &Value| ["id", "window_id", "block_id"].iter().all(|&k| started.data[k].as_str().is_some_and(|s| !s.is_empty()) && row[k] == started.data[k]);
    if !event.is_null() && !same_tab(&event) {
        return fail("the answer came from a different tab. No tab was closed.", 1);
    }
    let read = asked("status", vec![id.clone(), "--json".into()], None);
    let status = if read.ok && same_tab(&read.data) && started.data["started_at"].is_i64() && read.data["started_at"] == started.data["started_at"] && read.data["answers"] == given {
        read.data
    } else {
        Value::Null
    };
    let last = event["last_message"].as_str().or(status["last_message"].as_str()).map(str::to_owned);
    let decision = |row: &Value| match row["state"].as_str()? {
        "waiting_question" => Some("question"),
        "waiting_approval" => Some("approval"),
        _ => None,
    };
    if matches!(how, "done" | "error")
        && let Some(reason) = decision(&status)
    {
        how = reason;
        event = status.clone();
    }
    // A turn's end with no message of the agent's is not its prompt's
    // own turn's end, whatever it answers: said, and never a success.
    // (An agent that had done nothing was once reported done, exit 0,
    // `last_message` null: "we nearly read 'no findings' from it", the
    // ShiftUp lead, 2026-11-27, item 46.)
    if how == "done" && last.as_deref().is_none_or(|m| m.trim().is_empty()) {
        how = "silent";
    }
    if let (Some(path), Some(text)) = (&out, &last) {
        let dest = Path::new(path);
        let tmp = dest.with_extension(format!("olo-tmp-{}", std::process::id()));
        let written = dest.parent().filter(|d| !d.as_os_str().is_empty()).map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&tmp, text)).and_then(|()| std::fs::rename(&tmp, dest));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            // (Its message is still printed, and its tab kept: nothing is lost with the file.)
            eprintln!("olo agent run: couldn't write {path}: {e}");
            keep = true;
        }
    }
    // A turn can end while the job it started is still running. Ask the
    // service to check again at close. An older service sees no target.
    let mut stopped = false;
    if !keep
        && matches!(how, "done" | "error" | "silent")
        && status["running"] == true
        && matches!(status["state"].as_str(), Some("idle" | "done" | "error"))
        && status.get("waiting_on").is_some()
        && super::ops::no_run_tasks(&status)
    {
        let finish = json!({"finish_run":{
            "id":id, "window_id":status["window_id"], "block_id":status["block_id"], "started_at":status["started_at"], "answers":given
        }});
        let result = asked("stop", Vec::new(), Some(finish));
        stopped = result.ok;
        if result.code == 3
            && let Some(reason) = decision(&result.data)
        {
            how = reason;
            event = result.data;
        }
    }
    let (code, said) = match how {
        "done" => (0, String::new()),
        "unanswered" => (1, format!("`{name}` came to rest without taking its prompt up")),
        "silent" => (1, format!("`{name}` came to rest with no message of its own to give: it never took its prompt up (or its conversation couldn't be read)")),
        "question" => (3, format!("`{name}` stands on a question (its tab is kept: `olo agent send {name} …`, or look): {}", event["summary"].as_str().unwrap_or_default())),
        "approval" => {
            (3, format!("`{name}` asks leave (its tab is kept: `olo agent approve {name} --once|--no`): {}", event["approval"]["command"].as_str().or(event["summary"].as_str()).unwrap_or_default()))
        }
        "error" => (1, format!("`{name}` failed: {}", event["error"].as_str().or(event["summary"].as_str()).unwrap_or_default())),
        "exit" => (1, format!("`{name}` exited before its turn ended ({})", event["summary"].as_str().unwrap_or("exited"))),
        _ => (124, format!("`{name}` had not ended its turn after {} s (its tab is kept)", timeout.unwrap_or(0))),
    };
    if as_json {
        let payload = json!({
            "ok": code == 0, "ended_as": how, "id": id, "name": name, "last_message": last, "answers": event["answers"],
            "cli_session_id": status["cli_session_id"], "transcript_path": status["transcript_path"], "out": out.filter(|_| last.is_some()),
            "stopped": stopped, "cursor": cursor, "minder": started.data["minder"],
        });
        println!("{payload}");
    } else if let Some(text) = &last {
        println!("{}", text.trim_end());
    }
    let _ = std::io::stdout().flush();
    if code != 0 {
        eprintln!("olo agent run: {said}");
    }
    code
}

/// `olo agent watch … --follow`: a watch that goes on. Each thing
/// waited for is printed as it comes and the watch goes on from it,
/// until it is stopped (the ShiftUp lead's item 38, 2026-11-27: "a lead
/// must keep one wait running over all its children and start it again
/// each time it returns, and a child nobody waits on waits unseen").
/// Run by a harness that gives each line of a running command to its
/// agent as it is printed (Claude Code's Monitor), it is a word to the
/// parent with no wait of its own to keep: an escalation, a turn's end
/// with its message whole, a failure, an end, each once. Without
/// `--since` it begins from now (nothing that was is said again).
fn follow_watch(args: Vec<String>, asked: &dyn Fn(&str, Vec<String>) -> Response, asked_watch: &dyn Fn(Vec<String>, Option<u64>) -> (Response, Option<Receipt>)) -> i32 {
    let (mut rest, mut since, mut as_json) = (Vec::with_capacity(args.len()), None::<u64>, false);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--follow" => {}
            "--json" => as_json = true,
            // (Each asking's own: this command's time is until it is stopped.)
            "--timeout" => {
                it.next();
            }
            "--since" => since = it.next().and_then(|s| s.parse().ok()),
            a if a.starts_with("--since=") => since = a["--since=".len()..].parse().ok(),
            a if a.starts_with("--timeout=") => {}
            _ => rest.push(arg),
        }
    }
    let from_now = since.is_none();
    let mut cursor = match since {
        Some(cursor) => cursor,
        None => {
            let listed = asked("list", vec!["--fast".into(), "--json".into()]);
            match listed.data["cursor"].as_u64() {
                Some(cursor) => cursor,
                None => return print_answer(listed),
            }
        }
    };
    // Preserve the initial cursor as a lower bound for standing catch-up when
    // following from now (rebasing on `"reset"`): excludes pre-start prompts at
    // or before `start_cursor`, still catches post-start prompts even if evicted
    // from the ring, and stays wire-compatible with held `PROTO == 1` services.
    let mut standing_after = from_now.then_some(cursor);
    loop {
        let mut args = rest.clone();
        args.extend(["--since".to_owned(), cursor.to_string(), "--timeout".to_owned(), "90".to_owned(), "--json".to_owned()]);
        let (told, receipt) = asked_watch(args, standing_after);
        if let Some(c) = told.data["cursor"].as_u64() {
            cursor = c;
        }
        if !told.ok {
            if told.code == 124 {
                continue;
            }
            return print_held(told, receipt);
        }
        if told.data["event"].as_str() == Some("reset") && standing_after.is_some() {
            standing_after = Some(cursor);
        }
        let ev = &told.data;
        if as_json {
            println!("{ev}");
        } else {
            // (One line that says who and what, then its message whole:
            // lines printed together reach an agent together.)
            let who = ev["name"].as_str().or(ev["id"].as_str()).unwrap_or_default();
            let what = ev["event"].as_str().unwrap_or_default();
            let head = match what {
                "reset" => "the cursor was past the log's end: watching from now".to_owned(),
                "escalation" => format!("{who}: escalation"),
                "waiting_approval" => format!("{who}: asks leave: {}", ev["approval"]["command"].as_str().or(ev["summary"].as_str()).unwrap_or_default()),
                "waiting_question" => format!("{who}: asks: {}", ev["summary"].as_str().unwrap_or_default()),
                "exited" => format!("{who}: {}", ev["summary"].as_str().unwrap_or("exited")),
                "error" => format!("{who}: failed: {}", ev["error"].as_str().or(ev["summary"].as_str()).unwrap_or_default()),
                "minding" => format!("{who}: {}", ev["summary"].as_str().unwrap_or("minding")),
                other => format!("{who}: {other}"),
            };
            let body = match what {
                "escalation" => ev["summary"].as_str(),
                "idle" | "done" => ev["last_message"].as_str(),
                _ => None,
            };
            match body.map(str::trim_end).filter(|b| !b.is_empty()) {
                Some(body) => println!("{head} (cursor {cursor})\n{body}"),
                None => println!("{head} (cursor {cursor})"),
            }
        }
        // (Its receipt once it is out: `Receipt`.)
        if std::io::stdout().flush().is_ok()
            && let Some(receipt) = receipt
        {
            receipt.give();
        }
    }
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
pub(super) fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::RootDir => out.push("/"),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(seg) => out.push(seg),
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() && path.is_absolute() { PathBuf::from("/") } else { out }
}

fn matches_bridge_dir(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    trimmed.ends_with("/rex-commands") || trimmed.ends_with("/olo/rex/bin") || trimmed.ends_with("/.olo/rex/bin")
}

/// True when `dir` is an Olo desktop-bridge command directory (after resolving
/// symlinks through the original path OR after lexical normalization) that must
/// stay fenced out of `--desktop none` / `--desktop screens=…` child tabs.
pub(super) fn is_bridge_path_dir(dir: &str) -> bool {
    let p = Path::new(dir);
    if std::fs::canonicalize(p).is_ok_and(|canon| matches_bridge_dir(&canon)) {
        return true;
    }
    let norm = normalize_lexical_path(p);
    matches_bridge_dir(&norm) || std::fs::canonicalize(&norm).is_ok_and(|canon| matches_bridge_dir(&canon))
}

/// What a child takes of this shell's environment: desktop bridge variables and
/// bridge `PATH` dirs (`PATH_PREPEND`, honored only under `--desktop inherit`),
/// plus non-bridge `PATH` dirs (`PATH_EXTRA`, honored for all desktop policies
/// when the caller did not set `--env PATH=…`, so systemd-started Rex servers
/// with minimal `PATH` still find installed CLIs like `agy`, `claude`, `codex`).
///
/// Relative `PATH` entries are resolved against actual `cwd` (and dropped if
/// empty, bare `.`, or if `cwd` is unavailable so they can never resolve
/// against a child's `--cwd`). Existing paths are canonicalized through their
/// original path BEFORE lexical `..` collapsing so symlinked `../` targets are
/// never shifted to a different directory; bridge directories are fenced on
/// both original and canonical paths, and entries are emitted in caller order.
fn inherited_from_in<F: Fn(&str) -> Option<String>>(cwd: Option<&Path>, get: F) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in ["SSH_AUTH_SOCK", "BROWSER"] {
        if let Some(value) = get(name).filter(|v| !v.is_empty()) {
            out.push((name.to_owned(), value));
        }
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(path) = get("PATH") {
        for raw in path.split(':').filter(|d| !d.is_empty()) {
            let candidate = Path::new(raw);
            let raw_abs = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else if raw == "." {
                // Never forward bare `.` into a child's PATH.
                continue;
            } else if let Some(base) = cwd.filter(|c| c.is_absolute()) {
                base.join(candidate)
            } else {
                continue;
            };
            // Resolve existing entries via the real filesystem path FIRST so
            // `/symlink/../bin` resolves to the symlink target's parent rather
            // than shifting lexically to a different directory. When an entry
            // containing `..` does NOT exist on disk, NEVER lexically collapse
            // `..` across a potential symlink (which could select a completely
            // different existing directory): keep verbatim while still applying
            // lexical bridge-dir classification!
            let (resolved, lexical) = match std::fs::canonicalize(&raw_abs) {
                Ok(c) => (c.clone(), c),
                Err(_) => {
                    let lex = normalize_lexical_path(&raw_abs);
                    if raw_abs.components().any(|c| matches!(c, std::path::Component::ParentDir)) { (raw_abs.clone(), lex) } else { (lex.clone(), lex) }
                }
            };
            let resolved_str = resolved.to_string_lossy().into_owned();
            if resolved_str.is_empty() || !seen.insert(resolved_str.clone()) {
                continue;
            }
            let bridge = matches_bridge_dir(&resolved) || matches_bridge_dir(&lexical) || is_bridge_path_dir(&raw_abs.to_string_lossy());
            let key = if bridge { "PATH_PREPEND" } else { "PATH_EXTRA" };
            out.push((key.to_owned(), resolved_str));
        }
    }
    out
}

/// What a child with the desktop's leave (`--desktop inherit`) or clean non-bridge
/// `PATH` takes of this shell's environment.
fn inherited() -> Vec<(String, String)> {
    let cwd = std::env::current_dir().ok().or_else(|| std::env::var_os("PWD").map(PathBuf::from).filter(|p| p.is_absolute()));
    inherited_from_in(cwd.as_deref(), |name| std::env::var(name).ok())
}

struct Refused(String, i32);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validates arguments for the restricted `mind-send` entry point called by
/// a minder's `mind` script: allows only `<TARGET>`, plain text (`--text` or
/// positional), `--enter`/`--submit`, `--paste`, `--json`, `--`, and chooser
/// navigation `--key` names. Explicitly refuses `--wait`, `--out`, `--timeout`,
/// `--file`, `--force`, `--ctrl`, `--verify`, and unknown options.
fn validate_mind_send_args(args: &[String]) -> Result<(), (String, i32)> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--" => break,
            "--enter" | "--submit" | "--paste" | "--json" => {}
            "--text" => {
                i += 1;
                if i >= args.len() {
                    return Err(("--text requires text".into(), 2));
                }
            }
            s if s.starts_with("--text=") => {}
            "--key" => {
                i += 1;
                let Some(k) = args.get(i) else {
                    return Err(("--key requires a chooser key name".into(), 2));
                };
                if !olo_rex_link::agents::is_minder_chooser_key(k) {
                    return Err((format!("a minder may not send `--key {k}` (only chooser keys: Up, Down, Left, Right, Tab, Shift+Tab, Space, Backspace, Enter, Escape)"), 69));
                }
            }
            s if s.starts_with("--key=") => {
                let k = &s["--key=".len()..];
                if !olo_rex_link::agents::is_minder_chooser_key(k) {
                    return Err((format!("a minder may not send `--key {k}` (only chooser keys: Up, Down, Left, Right, Tab, Shift+Tab, Space, Backspace, Enter, Escape)"), 69));
                }
            }
            "--wait" | "--out" | "--timeout" | "--file" | "--force" | "--ctrl" | "--verify" => {
                return Err((format!("`{a}` is not allowed from a minder's `mind send`"), 69));
            }
            s if s.starts_with("--out=") || s.starts_with("--timeout=") || s.starts_with("--file=") || s.starts_with("--ctrl=") => {
                return Err((format!("`{s}` is not allowed from a minder's `mind send`"), 69));
            }
            s if s.starts_with('-') => {
                return Err((format!("unknown `mind send` option `{s}`"), 2));
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// The files a command names are this side's to read: `start
/// --prompt-file PATH` is `--prompt` with what the file says, `send
/// --file PATH` is its text sent whole as a paste, and a minder's rules
/// (`start … --rules PATH`, `mind … --rules PATH`) are `--rules-text`
/// with what the file says. Nothing after `--` is touched.
fn with_files(sub: &str, args: Vec<String>) -> Result<Vec<String>, Refused> {
    // (The flag, what it is in a refusal, and what it becomes: the text
    // after these, and these after the text.)
    type Named = (&'static str, &'static str, &'static [&'static str], &'static [&'static str]);
    const RULES: [Named; 3] = [("--rules", "rules", &["--rules-text"], &[]), ("--rules-file", "rules", &["--rules-text"], &[]), ("--approve-all-but", "list", &["--approve-all-but-text"], &[])];
    let named: Vec<Named> = match sub {
        "start" | "spawn" | "run" | "resume" => [("--prompt-file", "prompt", &["--prompt"][..], &[][..])].into_iter().chain(RULES).collect(),
        "mind" | "minder" => RULES.to_vec(),
        "send" | "input" => vec![("--file", "send", &["--text"], &["--paste"])],
        "tell" | "message" => vec![("--file", "tell", &["--text"], &[])],
        _ => return Ok(args),
    };
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut it = args.into_iter();
    'args: while let Some(arg) = it.next() {
        if arg == "--" {
            out.push(arg);
            out.extend(it);
            break;
        }
        for (flag, what, before, after) in &named {
            let path = if arg == *flag {
                Some(it.next().ok_or_else(|| Refused(format!("{flag} requires a file path"), 2))?)
            } else {
                arg.strip_prefix(flag).and_then(|rest| rest.strip_prefix('=')).map(str::to_owned)
            };
            let Some(path) = path else { continue };
            let body = if *what == "tell" {
                let mut bytes = Vec::new();
                std::fs::File::open(&path).and_then(|file| file.take(AgentTell::LIMIT as u64 + 1).read_to_end(&mut bytes)).map_err(|e| Refused(format!("couldn't read tell file {path}: {e}"), 1))?;
                bytes
            } else {
                std::fs::read(&path).map_err(|e| Refused(format!("couldn't read {what} file {path}: {e}"), 1))?
            };
            out.extend(before.iter().map(|s| (*s).to_owned()));
            out.push(String::from_utf8_lossy(&body).into_owned());
            out.extend(after.iter().map(|s| (*s).to_owned()));
            continue 'args;
        }
        out.push(arg);
    }
    Ok(out)
}

/// Whether asking twice does nothing twice (so it may be asked again of
/// a service started in place of one that ended).
fn retriable(op: &str) -> bool {
    matches!(op, "list" | "ls" | "status" | "read" | "tail" | "watch" | "wait" | "focus" | "prune")
}

/// [`print_answer`], and the answer's receipt given once its output is
/// written and flushed ([`Receipt`]): never where it couldn't be.
fn print_held(answer: Response, receipt: Option<Receipt>) -> i32 {
    let mut out = std::io::stdout().lock();
    if out.write_all(answer.stdout.as_bytes()).and_then(|()| out.flush()).is_ok()
        && let Some(receipt) = receipt
    {
        receipt.give();
    }
    drop(out);
    print_answer(Response { stdout: String::new(), ..answer })
}

/// Earlier desktops close their input after a single JSON request.
/// They have no return channel for receipts.
fn plain_request(mut input: impl std::io::Read, mut out: impl std::io::Write, ask: impl FnOnce(&Request) -> (Response, Option<Receipt>)) -> i32 {
    let mut text = String::new();
    let _ = input.read_to_string(&mut text);
    let Ok(mut req) = serde_json::from_str::<Request>(text.trim()) else {
        let _ = writeln!(out, "{}", json!({ "ok": false, "stderr": "olo agent: a request that isn't one\n", "code": 2 }));
        return 2;
    };
    req.proto = PROTO;
    for cap in caps() {
        if !req.caps.contains(&cap) {
            req.caps.push(cap);
        }
    }
    let (answer, receipt) = ask(&req);
    let line = serde_json::to_string(&answer).unwrap_or_default() + "\n";
    if out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_ok()
        && let Some(receipt) = receipt
    {
        receipt.give();
    }
    0
}

fn ready(fd: i32, events: i16, by: Instant) -> Option<()> {
    let mut item = libc::pollfd { fd, events, revents: 0 };
    loop {
        let left = by.checked_duration_since(Instant::now())?;
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: the caller still owns this descriptor. Poll writes
        // the returned flags into the one entry supplied here.
        let n = unsafe { libc::poll(&mut item, 1, ms) };
        if n >= 0 {
            return (n == 1 && item.revents & events != 0).then_some(());
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

fn desktop_line(input: &mut (impl std::io::Read + AsRawFd), limit: usize, by: Instant) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut buf = [0; 8192];
    while line.len() < limit {
        ready(input.as_raw_fd(), libc::POLLIN, by)?;
        let room = (limit - line.len()).min(buf.len());
        let n = input.read(&mut buf[..room]).ok()?;
        if n == 0 {
            break;
        }
        line.extend_from_slice(&buf[..n]);
        if buf[..n].contains(&b'\n') {
            return (line.iter().position(|&b| b == b'\n') == Some(line.len() - 1)).then_some(line);
        }
    }
    None
}

fn desktop_write(out: &mut (impl std::io::Write + AsRawFd), mut bytes: &[u8], by: Instant) -> Option<()> {
    while !bytes.is_empty() {
        ready(out.as_raw_fd(), libc::POLLOUT, by)?;
        // A writable pipe has room for an atomic write. A full answer
        // may be much larger, so check the deadline between chunks.
        let n = out.write(&bytes[..bytes.len().min(libc::PIPE_BUF)]).ok()?;
        if n == 0 {
            return None;
        }
        bytes = &bytes[n..];
    }
    out.flush().ok()
}

fn watch_proxy(mut input: impl std::io::Read + AsRawFd, mut output: impl std::io::Write + AsRawFd, ask: impl FnOnce(&Request) -> (Response, Option<Receipt>)) -> Option<()> {
    let by = Instant::now() + WATCH_HELLO_WITHIN;
    let request = desktop_line(&mut input, WATCH_REQUEST_MAX, by)?;
    let json = request.strip_prefix(WATCH_RELAY.as_bytes())?.strip_prefix(b" ")?;
    let mut req: Request = serde_json::from_slice(json).ok()?;
    if !matches!(req.op.as_str(), "watch" | "wait") {
        return None;
    }
    req.proto = PROTO;
    req.caps = caps();
    desktop_write(&mut output, format!("{WATCH_RELAY}\n").as_bytes(), by)?;
    let (answer, receipt) = ask(&req);
    // The service allows five seconds for a held reply. Give back
    // its token only after the desktop has read and parsed the line.
    let by = Instant::now() + Duration::from_secs(4);
    let mut bytes = serde_json::to_vec(&WatchDelivery { held: receipt.is_some(), answer }).ok()?;
    bytes.push(b'\n');
    if bytes.len() > WATCH_REPLY_MAX {
        return None;
    }
    desktop_write(&mut output, &bytes, by)?;
    if let Some(receipt) = receipt {
        if desktop_line(&mut input, WATCH_RECEIVED.len() + 1, by)? != WATCH_RECEIVED {
            return None;
        }
        receipt.give();
    }
    Some(())
}

#[cfg(test)]
pub(super) fn forward_watch_on(stream: UnixStream, desktop: UnixStream) {
    let limit = Duration::from_secs(3);
    desktop.set_write_timeout(Some(limit)).unwrap();
    desktop.set_read_timeout(Some(limit)).unwrap();
    stream.set_write_timeout(Some(limit)).unwrap();
    let _ = watch_proxy(desktop.try_clone().unwrap(), desktop, |req| match exchange_within(stream, req, limit) {
        Asked::Held(answer, receipt) => (answer, Some(receipt)),
        Asked::Answer(answer) => (answer, None),
        _ => panic!("private service never answered the watch"),
    });
}

fn print_answer(answer: Response) -> i32 {
    let _ = std::io::stdout().write_all(answer.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().write_all(answer.stderr.as_bytes());
    if answer.ok {
        0
    } else if answer.code != 0 {
        answer.code
    } else {
        1
    }
}

/// The receipt of an answer the service keeps until it is known to have
/// arrived (`wire::CAP_RECEIPT`): given on the connection the answer came
/// by, once what it says has been passed on (printed and flushed,
/// [`print_held`]; at once where it is only read, [`ask`]). Dropped
/// ungiven, the connection ends and the service tells it again.
struct Receipt {
    stream: UnixStream,
    token: u64,
}

impl Receipt {
    fn give(mut self) {
        let _ = self.stream.set_write_timeout(Some(WATCH_HELLO_WITHIN));
        if self.stream.write_all(format!("{} {}\n", olo_rex_link::agents::wire::RECEIPT_ACK, self.token).as_bytes()).is_ok() {
            let _ = self.stream.flush();
            // Wait (bounded) for the service to finish persisting the watermark
            // and shut down its write half (older services already shut down
            // immediately, returning Ok(0) with zero delay).
            let _ = self.stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut eof = [0u8; 1];
            let _ = self.stream.read(&mut eof);
        }
    }
}

/// How asking went.
enum Asked {
    Answer(Response),
    /// An answer the service keeps until its [`Receipt`] is given.
    Held(Response, Receipt),
    /// The connection ended before the service took the request:
    /// nothing was done.
    NotTaken,
    /// It ended after: what was done isn't known.
    Lost,
    /// The service took it and had not answered when its time was up
    /// (that many seconds): what was done isn't known.
    Late(u64),
}

/// One request sent, and what came of it: the service's mark that it
/// took it (an empty line), then its answer.
fn exchange(stream: UnixStream, req: &Request) -> Asked {
    exchange_within(stream, req, answer_within(req))
}

/// How long the service has to answer a request: a `watch` its own
/// time and half a minute (ten minutes where it names none, as the
/// service has it); anything else two minutes, which is many times what
/// the slowest of them takes (a start with its folders' trust, a stop
/// that waits for programs to end). No request waits for ever: a `run`
/// in a test here sat 3 h 45 min on a service that had taken its
/// request and never answered it, its own `--timeout 40` notwithstanding
/// (found still waiting, 2026-11-27).
fn answer_within(req: &Request) -> Duration {
    if req.op != "watch" {
        return Duration::from_secs(120);
    }
    let seconds = |v: &str| v.trim_end_matches('s').parse::<u64>().ok();
    let mut named = None;
    let mut args = req.args.iter();
    while let Some(arg) = args.next() {
        if arg == "--timeout" {
            named = args.next().and_then(|v| seconds(v)).or(named);
        } else if let Some(v) = arg.strip_prefix("--timeout=") {
            named = seconds(v).or(named);
        }
    }
    // (Or its structured form: `rex do olo.agent.watch --args '{"timeout": N}'`.)
    let named = named.or_else(|| req.obj.as_ref().and_then(|o| o["timeout"].as_u64()));
    Duration::from_secs(named.unwrap_or(600).min(3600) + 30)
}

fn exchange_within(stream: UnixStream, req: &Request, within: Duration) -> Asked {
    exchange_from(stream, req, within, option_env!("OLO_RELEASE_TAG"))
}

/// Stamp both ordinary requests and follow subscriptions here, after
/// decoding any request forwarded by the desktop. The borrowed request
/// can contain several MiB of prompt text.
fn service_line(req: &Request, release: Option<&str>) -> serde_json::Result<String> {
    #[derive(serde::Serialize)]
    struct Outgoing<'a> {
        #[serde(flatten)]
        request: &'a Request,
        #[serde(skip_serializing_if = "Option::is_none")]
        release_tag: Option<&'a str>,
    }
    serde_json::to_string(&Outgoing { request: req, release_tag: release })
}

fn exchange_from(mut stream: UnixStream, req: &Request, within: Duration, release: Option<&str>) -> Asked {
    let Ok(mut line) = service_line(req, release) else { return Asked::NotTaken };
    line.push('\n');
    if matches!(req.op.as_str(), "watch" | "wait") && stream.set_write_timeout(Some(within.min(WATCH_HELLO_WITHIN))).is_err() {
        return Asked::NotTaken;
    }
    if stream.write_all(line.as_bytes()).is_err() {
        return Asked::NotTaken;
    }
    let _ = stream.set_read_timeout(Some(within));
    let late = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut);
    let mut lines = BufReader::new(stream);
    let mut taken = String::new();
    let limit = if matches!(req.op.as_str(), "watch" | "wait") { WATCH_REPLY_MAX as u64 } else { u64::MAX };
    match (&mut lines).take(limit).read_line(&mut taken) {
        Ok(0) => return Asked::NotTaken,
        Ok(_) => {}
        Err(e) if late(&e) => return Asked::Late(within.as_secs()),
        Err(_) => return Asked::NotTaken,
    }
    let mut answer = String::new();
    // (A service from before the mark answers at once.)
    let said = if taken.trim().is_empty() {
        match (&mut lines).take(limit).read_line(&mut answer) {
            Ok(_) => answer.as_str(),
            Err(e) if late(&e) => return Asked::Late(within.as_secs()),
            Err(_) => "",
        }
    } else {
        taken.as_str()
    };
    if said.len() as u64 == limit && !said.ends_with('\n') {
        return Asked::Lost;
    }
    match serde_json::from_str::<Response>(said.trim()) {
        Ok(answer)
            if req.op == "adopt"
                && answer.ok
                && (answer.code != 0 || !said.ends_with('\n') || !req.obj.as_ref().is_some_and(|batch| olo_rex_link::agents::SubagentRegistry::adoption_confirmed(batch, &answer.data))) =>
        {
            Asked::Answer(Response::err("adopt", "the host did not confirm saving every child. Keep the local records and retry after the service updates.", 69))
        }
        Ok(mut answer) => match answer.data["receipt"].as_u64() {
            // (A delivery the service keeps for this asker until it is
            // known to have arrived, its line not ended: not known to be
            // whole, and never said to have come, so the service tells it
            // again: lost here too, as the two sides agree. Astra, round 1.)
            Some(_) if !said.ends_with('\n') => Asked::Lost,
            // (Its receipt, to be given once it is passed on: the token is
            // the wire's, never part of what is printed.)
            Some(token) => {
                if let Some(data) = answer.data.as_object_mut() {
                    data.remove("receipt");
                }
                Asked::Held(answer, Receipt { stream: lines.into_inner(), token })
            }
            None => Asked::Answer(answer),
        },
        Err(_) => Asked::Lost,
    }
}

/// Peer PID of a connected Unix domain stream via `SO_PEERCRED`.
fn peer_pid(stream: &UnixStream) -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
        if rc == 0 && cred.pid > 0 { Some(cred.pid) } else { None }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        None
    }
}

type ConnectedSocket = (UnixStream, Option<(u64, u64)>, Option<i32>);

/// Captures `socket_identity(path)` immediately before `UnixStream::connect`
/// and `SO_PEERCRED` peer PID on the resulting stream so handover detection
/// never samples a post-rebind successor's inode or stalls on inode reuse.
fn connect_with_identity(path: &Path) -> std::io::Result<ConnectedSocket> {
    let sock_id = socket_identity(path);
    let stream = UnixStream::connect(path)?;
    let pid = peer_pid(&stream);
    Ok((stream, sock_id, pid))
}

/// The service's socket, the service started where none answers.
fn connected(server: &Path, paths: &Paths) -> Result<ConnectedSocket, Box<Response>> {
    if let Ok(conn) = connect_with_identity(&paths.socket) {
        return Ok(conn);
    }
    let unavailable = |why: String| Box::new(Response { ok: false, stdout: String::new(), stderr: format!("olo agent: {why}\n"), code: UNAVAILABLE, data: Value::Null });
    // (Its log's last line, less when it was written and whose it is.)
    let last_word =
        || std::fs::read_to_string(&paths.log).ok().and_then(|log| log.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.split_once("olo agents: ").map_or(l, |(_, word)| word).to_owned()));
    let mut service = start_service(server, paths).map_err(|e| unavailable(format!("the agents service couldn't be started: {e}")))?;
    // (It listens once it has reached the Rex server and read what the
    // last one wrote: waited for here. Wait budget covers a slow handover
    // drain on the retiring predecessor. If the spawned helper exits 0 while
    // no socket answers — e.g. predecessor was finishing its drain — respawn
    // rather than spinning idly until timeout.)
    let until = Instant::now() + Duration::from_secs(60);
    let mut respawns = 0u8;
    loop {
        if let Ok(conn) = connect_with_identity(&paths.socket) {
            // (The one it started is its child for as long as this
            // command lives, a watch that goes on for hours: waited for
            // on a thread, so that when it ends, or ended at once because
            // another was there first, it isn't left a process that has
            // ended and is never collected. A follower had two such,
            // found 2026-11-27.)
            std::thread::spawn(move || {
                let _ = service.wait();
            });
            return Ok(conn);
        }
        if let Ok(Some(status)) = service.try_wait() {
            if !status.success() {
                return Err(unavailable(last_word().unwrap_or_else(|| "the agents service couldn't start".to_owned())));
            }
            if let Ok(conn) = connect_with_identity(&paths.socket) {
                return Ok(conn);
            }
            if respawns < 3 && Instant::now() < until {
                respawns += 1;
                std::thread::sleep(Duration::from_millis(50));
                service = start_service(server, paths).map_err(|e| unavailable(format!("the agents service couldn't be started: {e}")))?;
                continue;
            }
        }
        if Instant::now() >= until {
            return Err(unavailable(format!("the agents service isn't answering: {}", last_word().unwrap_or_else(|| "it didn't begin to listen".to_owned()))));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Environment variables forwarded from the launching shell when starting the
/// agents service. Test-only delay/barrier hooks (`OLO_REX_AGENTS_TEST_*`,
/// `OLO_REX_AGENTS_HANDOVER_WAIT_MS`) are forwarded ONLY when
/// `OLO_REX_AGENTS_DIR` is an absolute path (matching `Paths::of` so a
/// relative value can never leak test hooks into a live account service).
fn service_env_from<F: Fn(&str) -> Option<std::ffi::OsString>>(get: F) -> Vec<(&'static str, std::ffi::OsString)> {
    const BASE: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "PATH",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "REX_SERVER_SOCKET",
        "OLO_REX_AGENTS_DIR",
        "OLO_REX_AGENTS_MINDER_REPORTS_MS",
        "OLO_REX_AGENTS_MINDS_MOST",
        "OLO_REX_AGENTS_TAKEN_UP_MS",
        "OLO_REX_AGENTS_TURN_ON_MS",
    ];
    const ISOLATED_ONLY: &[&str] = &[
        "OLO_REX_AGENTS_TEST_START_HOLD_MS",
        "OLO_REX_AGENTS_TEST_MIND_HOLD_MS",
        "OLO_REX_AGENTS_TEST_WRITER_DELAY_MS",
        "OLO_REX_AGENTS_TEST_WRITER_BARRIER",
        "OLO_REX_AGENTS_TEST_DRAIN_MS",
        "OLO_REX_AGENTS_HANDOVER_WAIT_MS",
        "OLO_REX_AGENTS_TEST_RING",
        "OLO_REX_AGENTS_RECEIPT_MS",
        "OLO_REX_AGENTS_TEST_COMMIT_HOLD_MS",
    ];
    let isolated = olo_rex_link::agents::wire::is_isolated_agents_dir(get("OLO_REX_AGENTS_DIR").as_deref());
    let mut out = Vec::new();
    for &name in BASE {
        if let Some(value) = get(name) {
            out.push((name, value));
        }
    }
    if isolated {
        for &name in ISOLATED_ONLY {
            if let Some(value) = get(name) {
                out.push((name, value));
            }
        }
    }
    out
}

/// The build a service is started as: this one's, but while a hold is
/// there the build whose service last served (`wire::SERVING_BUILD`), where
/// its file is still there, the account's own and a program: the hold holds
/// the build, and a service of it that ended by itself is started again as
/// it, whichever build asks (L328: "a held service that has ended by
/// itself is started again by whichever build asks next").
/// The held build is opened once and checked through that very file (the
/// account's, a program, the identity its service said), and started
/// through it (`/proc/self/fd/N`, the second of what is returned held open
/// until it is): a file installed over its name between the look and the
/// start is never the one started (Astra, round 2). One replaced before the
/// look is said, and this build started in its place.
fn build_to_start(paths: &Paths, own: PathBuf) -> (PathBuf, Option<std::fs::File>) {
    use std::os::unix::fs::MetadataExt as _;
    // (Told to pass the hold: `tools/dev/host-upgrade --even-if-held`
    // starts the build it puts.)
    if std::env::var_os("OLO_REX_AGENTS_EVEN_IF_HELD").is_some_and(|v| !v.is_empty()) {
        return (own, None);
    }
    // (Where a service of this folder keeps to a hold: two folders up, as
    // `Service::hold_file` has it.)
    let hold = paths.dir.parent().and_then(|p| p.parent()).unwrap_or(&paths.dir).join("host-upgrade.hold");
    if !hold.exists() {
        return (own, None);
    }
    // (Its word read through one descriptor that never waits, a regular
    // file of a few lines at most: anything else in its place is no word.
    // Astra, round 3: a pipe there waited the command for ever.)
    let Some(said) = read_small(&paths.dir.join(olo_rex_link::agents::wire::SERVING_BUILD), 64 << 10) else { return (own, None) };
    use std::os::unix::ffi::OsStrExt as _;
    // Its path, and the identity of the file that served (a line each).
    let mut lines = said.split(|b| *b == b'\n');
    let held = PathBuf::from(std::ffi::OsStr::from_bytes(lines.next().unwrap_or_default()));
    let id: Option<(u64, u64)> = lines.next().and_then(|l| std::str::from_utf8(l).ok()).and_then(|l| {
        let (dev, ino) = l.split_once(' ')?;
        Some((dev.parse().ok()?, ino.parse().ok()?))
    });
    if !held.is_absolute() {
        return (own, None);
    }
    // (Opened `O_PATH`: nothing of it read, no wait on a pipe put at its
    // name; checked through what was opened, and started through it.
    // Astra, round 3: the open waited on such a pipe for ever.)
    let pinned = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(&held)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file() && m.uid() == uid() && m.mode() & 0o111 != 0 && id == Some((m.dev(), m.ino()))))
    };
    match pinned {
        Some(file) => {
            use std::os::fd::AsRawFd as _;
            (PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd())), Some(file))
        }
        None => {
            // (The build the hold holds isn't there as it served: said, and
            // this build started in its place.)
            eprintln!("olo agent: the held build ({}) is gone or was replaced since it served: this build's service is started instead", held.display());
            (own, None)
        }
    }
}

/// The small file at `path`, read through one descriptor that never waits
/// and never follows a link: a regular file of `most` bytes at most, or
/// none (a pipe, a device, a link, one too long, one that can't be read).
fn read_small(path: &Path, most: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > most {
        return None;
    }
    let mut said = Vec::new();
    file.take(most + 1).read_to_end(&mut said).ok()?;
    (said.len() as u64 <= most).then_some(said)
}

/// Starts this build's service, apart from this command (a session and
/// a process group of its own: it outlives the pane it was started
/// from), saying what it has to say in its log.
fn start_service(server: &Path, paths: &Paths) -> std::io::Result<std::process::Child> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::os::unix::process::CommandExt as _;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&paths.dir)?;
    // (Its log begun again where it has grown: the last service's words are enough.)
    let grown = std::fs::metadata(&paths.log).is_ok_and(|m| m.len() > 1 << 20);
    let log = std::fs::OpenOptions::new().create(true).append(!grown).write(true).truncate(grown).mode(0o600).open(&paths.log)?;
    // (`_held`: the held build's file, open until the service is started from it.)
    let (program, _held) = build_to_start(paths, std::env::current_exe()?);
    let mut command = std::process::Command::new(program);
    command.args(["agent", "--server"]).arg(server).arg("serve").stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log).current_dir("/");
    // The same service whoever starts it (a pane's shell, an agent in a
    // child tab, the desktop over SSH): of the asking shell's
    // environment only the account's own places. Nothing an agent set
    // for itself or its children reaches it (where an agent's files are
    // is read from that agent's own process, `agent::places_for_pid`).
    command.env_clear();
    for (name, value) in service_env_from(|k| std::env::var_os(k)) {
        command.env(name, value);
    }
    // SAFETY: between fork and exec, one call that is safe there.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // (Its own from here: this command looks at it only until it
    // listens, and its end is the system's to take up after.)
    command.spawn()
}

fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

/// Waits for a retiring predecessor's socket to disappear, change `(dev, ino)`,
/// or answer with a different `SO_PEERCRED` PID so a client descheduled across
/// unlink+rebind (or encountering inode reuse / `prev_id == None`) never stalls
/// for the full 60 s wait budget.
fn wait_for_handover_socket(path: &Path, prev_id: Option<(u64, u64)>, prev_pid: Option<i32>) {
    let until = Instant::now() + Duration::from_secs(60);
    let mut next_probe = Instant::now() + Duration::from_millis(50);
    while Instant::now() < until {
        match socket_identity(path) {
            None => break,
            Some(cur) if prev_id.is_some_and(|old| cur != old) => break,
            Some(_) => {
                if Instant::now() >= next_probe {
                    next_probe = Instant::now() + Duration::from_millis(60);
                    match UnixStream::connect(path) {
                        Ok(probe) => {
                            let new_pid = peer_pid(&probe);
                            drop(probe);
                            match prev_pid {
                                Some(old_pid) if new_pid.is_some_and(|p| p != old_pid) => break,
                                None if prev_id.is_none() => break,
                                _ => {}
                            }
                        }
                        Err(_) => {
                            if socket_identity(path).is_none() {
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Asks the service, starting one where none is. A service of an
/// earlier build hands over to this one's (it ends, having finished
/// what it was doing and written what it knows; this build's is started
/// and asked). A request the service never took is asked of the next
/// service whatever it is; one it took and didn't answer (it was killed)
/// is asked again only where asking twice does nothing twice.
fn ask(server: &Path, paths: &Paths, req: &Request, again: bool) -> Response {
    let (answer, receipt) = ask_held(server, paths, req, again);
    // (Read here, and used here: arrived.)
    if let Some(receipt) = receipt {
        receipt.give();
    }
    answer
}

/// [`ask`], with the receipt of an answer the service keeps until it is
/// known to have arrived, for its caller to give once it has passed the
/// answer on ([`Receipt`]).
fn ask_held(server: &Path, paths: &Paths, req: &Request, again: bool) -> (Response, Option<Receipt>) {
    let lost = || Response {
        ok: false,
        stdout: String::new(),
        stderr: format!("olo agent {}: the agents service ended while it did this; look (`olo agent list`) before asking again\n", req.op),
        code: AGAIN,
        data: Value::Null,
    };
    for _ in 0..8 {
        let (stream, sock_id, peer) = match connected(server, paths) {
            Ok(conn) => conn,
            Err(unavailable) => return (*unavailable, None),
        };
        match exchange(stream, req) {
            // (Its handing over: wait until its socket disappears, changes inode, or answers from a new PID.)
            Asked::Answer(answer) if !answer.ok && answer.data["handover"] == true => {
                wait_for_handover_socket(&paths.socket, sock_id, peer);
            }
            Asked::Answer(answer) => return (answer, None),
            Asked::Held(answer, receipt) => return (answer, Some(receipt)),
            Asked::NotTaken => std::thread::sleep(Duration::from_millis(30)),
            Asked::Lost if again => std::thread::sleep(Duration::from_millis(30)),
            Asked::Lost => return (lost(), None),
            Asked::Late(secs) => {
                return (
                    Response {
                        ok: false,
                        stdout: String::new(),
                        stderr: format!(
                            "olo agent {}: the agents service took this and had not answered after {secs} s: it may be stuck (`olo agent ping` says whether it answers at all). What was done isn't known: look (`olo agent list`) before asking again\n",
                            req.op
                        ),
                        code: AGAIN,
                        data: Value::Null,
                    },
                    None,
                );
            }
        }
    }
    (lost(), None)
}

/// Decodes the line following a blank preamble line on a `follow` stream:
/// returns `FollowPreamble::Handover` ONLY on an explicit `data["handover"] == true`
/// response, and `FollowPreamble::Refused(resp)` for a held-incumbent or other
/// structured non-handover refusal so `follow` never stalls 60 s waiting for a
/// handover that the incumbent refused.
enum FollowPreamble {
    Handover,
    Refused(Response),
    Retry,
}

fn classify_follow_after_blank(second: Option<std::io::Result<String>>) -> FollowPreamble {
    let Some(Ok(line)) = second else {
        return FollowPreamble::Retry;
    };
    let Ok(resp) = serde_json::from_str::<Response>(line.trim()) else {
        return FollowPreamble::Retry;
    };
    if !resp.ok && resp.data["handover"] == true {
        FollowPreamble::Handover
    } else if !resp.ok {
        FollowPreamble::Refused(resp)
    } else {
        FollowPreamble::Retry
    }
}

/// `agent follow`: everything the service knows, then each change, a
/// line each, for as long as this command's input stays open (the
/// desktop closes it to end the following). Its status says why it
/// ended: 0 asked to, 75 the service went away (follow again).
///
/// `--tabs` (the desktop's): told the tabs agents made themselves too,
/// each under its parent (`wire::CAP_TABS`).
fn follow(server: &Path, paths: &Paths, escalations: bool, tabs: bool) -> i32 {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let mut caps = if escalations { vec![olo_rex_link::agents::wire::CAP_ESCALATION.to_owned()] } else { Vec::new() };
    if tabs {
        caps.push(olo_rex_link::agents::wire::CAP_TABS.to_owned());
    }
    let req = Request { proto: PROTO, op: "follow".into(), block: env("REX_BLOCK"), session: env("REX_SESSION"), caps, ..Default::default() };
    let Ok(mut line) = service_line(&req, option_env!("OLO_RELEASE_TAG")) else { return 1 };
    line.push('\n');
    for _ in 0..6 {
        let (stream, sock_id, peer) = match connected(server, paths) {
            Ok(conn) => conn,
            Err(e) => {
                let _ = std::io::stderr().write_all(e.stderr.as_bytes());
                return e.code;
            }
        };
        let Ok(mut to_service) = stream.try_clone() else { return 1 };
        if to_service.write_all(line.as_bytes()).is_err() {
            continue;
        }
        let mut frames = BufReader::new(stream).lines();
        // (A service of an earlier build answers by handing over: an
        // empty line and its structured response. Decode the second line and
        // wait ONLY on an explicit `handover: true` marker; a held-incumbent
        // refusal is reported immediately without waiting 60 s!)
        let first = match frames.next() {
            Some(Ok(first)) if first.trim().is_empty() => match classify_follow_after_blank(frames.next()) {
                FollowPreamble::Handover => {
                    wait_for_handover_socket(&paths.socket, sock_id, peer);
                    continue;
                }
                FollowPreamble::Refused(resp) => return print_answer(resp),
                FollowPreamble::Retry => {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
            },
            Some(Ok(first)) => {
                // (A direct refusal before the stream begins — e.g. a minder calling `follow`.)
                if let Ok(resp) = serde_json::from_str::<Response>(&first)
                    && !resp.ok
                    && resp.code != 0
                {
                    return print_answer(resp);
                }
                first
            }
            _ => continue,
        };
        // The input closing ends it: the service is told by its side closing.
        // (And this side is told it was asked to, before the closing:
        // the closing ends the reading below at once, and whichever of
        // the two threads came first said why the command ended. With
        // the computer busy the reading did, and a following that was
        // asked to end said "the service went away, follow again": 75
        // for 0, one run in a few of the tests under load, 2026-11-26.)
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let told = asked.clone();
        std::thread::spawn(move || {
            let mut sink = [0u8; 256];
            let mut stdin = std::io::stdin().lock();
            while stdin.read(&mut sink).is_ok_and(|n| n > 0) {}
            told.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = to_service.shutdown(std::net::Shutdown::Both);
            std::process::exit(0);
        });
        let mut stdout = std::io::stdout().lock();
        for frame in std::iter::once(Ok(first)).chain(frames) {
            let Ok(frame) = frame else { break };
            if writeln!(stdout, "{frame}").and_then(|()| stdout.flush()).is_err() {
                return 0;
            }
        }
        return if asked.load(std::sync::atomic::Ordering::SeqCst) { 0 } else { AGAIN };
    }
    AGAIN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_with_an_older_desktop_or_service_keeps_its_original_reply() {
        use std::net::Shutdown;

        let request = r#"{"proto":1,"op":"watch","args":["worker"]}"#;
        let payload = json!({"id":"sa-w","event":"approval","cursor":7});
        let answer = || Response::ok(String::new(), payload.clone());
        let mut plain = Vec::new();
        let (held, mut witness) = UnixStream::pair().unwrap();
        witness.shutdown(Shutdown::Write).unwrap();
        witness.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let status = plain_request(request.as_bytes(), &mut plain, |_| (answer(), Some(Receipt { stream: held, token: 17 })));
        assert_eq!(status, 0);
        assert_eq!(serde_json::from_slice::<Response>(&plain).unwrap().data, payload);
        let mut received = String::new();
        witness.read_to_string(&mut received).unwrap();
        assert_eq!(received, "ack 17\n");

        let marked = format!("{WATCH_RELAY} {request}\n");
        assert_eq!(plain_request(marked.as_bytes(), Vec::new(), |_| panic!("a plain helper submitted a framed watch")), 2);
        let (mut older, stream) = UnixStream::pair().unwrap();
        writeln!(older, "{}", serde_json::to_string(&answer()).unwrap()).unwrap();
        let (mut desktop, helper) = UnixStream::pair().unwrap();
        desktop.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        desktop.write_all(marked.as_bytes()).unwrap();
        desktop.shutdown(Shutdown::Write).unwrap();
        forward_watch_on(stream, helper);
        let mut response = String::new();
        desktop.read_to_string(&mut response).unwrap();
        let delivery: WatchDelivery = serde_json::from_str(response.strip_prefix(&format!("{WATCH_RELAY}\n")).unwrap()).unwrap();
        assert!(!delivery.held);
        assert_eq!(delivery.answer.data, payload);
    }

    #[test]
    fn the_watch_relay_rejects_other_actions_and_an_incomplete_receipt() {
        use std::net::Shutdown;

        for op in ["send", "wait"] {
            let (mut desktop, pipe) = UnixStream::pair().unwrap();
            let (held, mut witness) = UnixStream::pair().unwrap();
            witness.shutdown(Shutdown::Write).unwrap();
            witness.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            writeln!(desktop, "{WATCH_RELAY} {}", json!({"proto":1,"op":op})).unwrap();
            let forwarded = watch_proxy(pipe.try_clone().unwrap(), pipe, |_| {
                assert_eq!(op, "wait");
                desktop.write_all(b"received").unwrap();
                desktop.shutdown(Shutdown::Write).unwrap();
                (Response::ok(String::new(), json!({"id":"sa-w","event":"done","cursor":8})), Some(Receipt { stream: held, token: 8 }))
            });
            assert!(forwarded.is_none());
            let mut received = Vec::new();
            witness.read_to_end(&mut received).unwrap();
            assert!(received.is_empty());
        }
    }

    #[test]
    fn a_forwarded_request_carries_the_running_helpers_release() {
        let req: Request = serde_json::from_value(json!({"op":"ping","proto":PROTO,"release_tag":"v2099.12.31"})).unwrap();
        for release in [Some("v2026.12.29.10"), None] {
            let (ours, mut peer) = UnixStream::pair().unwrap();
            writeln!(peer, "\n{}", serde_json::to_string(&Response::ok(String::new(), json!({}))).unwrap()).unwrap();
            assert!(matches!(exchange_from(ours, &req, Duration::from_secs(2), release), Asked::Answer(_)));
            let mut line = String::new();
            BufReader::new(peer).read_line(&mut line).unwrap();
            let sent: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(sent["release_tag"].as_str(), release);
        }
    }

    #[test]
    fn an_adoption_needs_a_durable_reply_even_for_duplicates() {
        let req = Request { op: "adopt".into(), obj: Some(json!({"agents": [{"id": "sa-old"}]})), ..Default::default() };
        for (data, accepted) in
            [(json!({"ok": true, "adopted": 0}), false), (json!({"ok": true, "adopted": 0, "durable_ids": ["sa-other"]}), false), (json!({"ok": true, "adopted": 0, "durable_ids": ["sa-old"]}), true)]
        {
            let (ours, mut peer) = UnixStream::pair().unwrap();
            let reply = Response::ok("Took over 0 child record(s).\n".into(), data);
            writeln!(peer, "\n{}", serde_json::to_string(&reply).unwrap()).unwrap();
            let Asked::Answer(answer) = exchange_within(ours, &req, Duration::from_secs(2)) else { panic!("expected a reply") };
            assert_eq!(answer.ok, accepted, "{answer:?}");
            assert_eq!(answer.stdout.contains("Took over"), accepted);
        }
    }

    /// The held build is started through the very file that was checked: a
    /// file put over its name after the look is never the one started
    /// (Astra, round 2), and one put there before it is said, and this build
    /// started in its place.
    #[test]
    fn the_held_build_is_started_through_the_file_checked() {
        use std::os::unix::fs::MetadataExt as _;
        let (_fixture, dir) = crate::scratch::new("agent-held-test");
        let svc = dir.join("st/olo/agents/svc");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(dir.join("st/olo/host-upgrade.hold"), "held\n").unwrap();
        let paths = Paths { dir: svc.clone(), registry: svc.join("registry.json"), events: svc.join("events.jsonl"), lock: svc.join("lock"), log: svc.join("log"), socket: svc.join("sock") };
        let held = dir.join("olo-rex-link-held");
        std::fs::copy("/usr/bin/true", &held).unwrap();
        let m = std::fs::metadata(&held).unwrap();
        std::fs::write(svc.join(olo_rex_link::agents::wire::SERVING_BUILD), format!("{}\n{} {}\n", held.display(), m.dev(), m.ino())).unwrap();
        let own = PathBuf::from("/usr/bin/false");
        let (program, pinned) = build_to_start(&paths, own.clone());
        assert!(program.starts_with("/proc/self/fd/") && pinned.is_some(), "started through the file checked: {}", program.display());
        // Another build put over its name after the look: the one checked is the one started.
        let other = dir.join("olo-rex-link-other");
        std::fs::copy("/usr/bin/false", &other).unwrap();
        std::fs::rename(&other, &held).unwrap();
        let status = std::process::Command::new(&program).status().unwrap();
        assert!(status.success(), "the file put over its name was started");
        drop(pinned);
        // Put there before the look: this build, and said.
        let (program, pinned) = build_to_start(&paths, own.clone());
        assert_eq!((program, pinned.is_none()), (own, true));
    }

    /// Nothing put in the place of the held build or of its word waits a
    /// command for ever: a pipe with no writer at either is refused, at
    /// once, and this build started (Astra, round 3: the open of the build
    /// and the read of its word each waited on such a pipe for ever).
    #[test]
    fn a_pipe_in_the_place_of_the_held_build_never_waits() {
        use std::os::unix::fs::MetadataExt as _;
        let (_fixture, dir) = crate::scratch::new("agent-held-pipe");
        let svc = dir.join("st/olo/agents/svc");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(dir.join("st/olo/host-upgrade.hold"), "held\n").unwrap();
        let paths = Paths { dir: svc.clone(), registry: svc.join("registry.json"), events: svc.join("events.jsonl"), lock: svc.join("lock"), log: svc.join("log"), socket: svc.join("sock") };
        let fifo = |at: &std::path::Path| {
            let c = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a NUL-terminated path of this test's own folder.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o700) }, 0);
        };
        // (Asked in a thread of its own, its answer awaited three seconds at
        // most; a pipe waited on is then let go by a writer.)
        let asked = |unstick: std::path::PathBuf| {
            let (said, heard) = std::sync::mpsc::channel();
            let paths =
                Paths { dir: paths.dir.clone(), registry: paths.registry.clone(), events: paths.events.clone(), lock: paths.lock.clone(), log: paths.log.clone(), socket: paths.socket.clone() };
            std::thread::spawn(move || {
                let _ = said.send(build_to_start(&paths, PathBuf::from("/usr/bin/false")).0);
            });
            let answer = heard.recv_timeout(std::time::Duration::from_secs(3)).ok();
            if answer.is_none() {
                let _ = std::fs::OpenOptions::new().write(true).open(&unstick);
            }
            answer
        };
        let mut wrong = Vec::new();
        // A pipe at the held build's name, its word naming it as it was.
        let held = dir.join("olo-rex-link-held");
        std::fs::copy("/usr/bin/true", &held).unwrap();
        let m = std::fs::metadata(&held).unwrap();
        std::fs::write(svc.join(olo_rex_link::agents::wire::SERVING_BUILD), format!("{}\n{} {}\n", held.display(), m.dev(), m.ino())).unwrap();
        std::fs::remove_file(&held).unwrap();
        fifo(&held);
        match asked(held.clone()) {
            Some(program) if program == std::path::Path::new("/usr/bin/false") => {}
            Some(program) => wrong.push(format!("a pipe at the held build's name, started: {}", program.display())),
            None => wrong.push("a pipe at the held build's name: waited on".to_owned()),
        }
        // A pipe in the place of its word.
        let word = svc.join(olo_rex_link::agents::wire::SERVING_BUILD);
        std::fs::remove_file(&word).unwrap();
        fifo(&word);
        match asked(word.clone()) {
            Some(program) if program == std::path::Path::new("/usr/bin/false") => {}
            Some(program) => wrong.push(format!("a pipe for its word, read as one: {}", program.display())),
            None => wrong.push("a pipe in the place of its word: waited on".to_owned()),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // The three responses a one-shot command reads before deciding
    // what to do with the tab. Only the synthetic service sees a stop.
    fn run_with_status(event: &str, status: Value, keep: bool) -> (i32, bool, String) {
        let (_fixture, dir) = crate::scratch::new("agent-run-answer");
        let out = dir.join("reply");
        let mut args = vec!["claude".into(), "--prompt".into(), "Check the port".into(), "--out".into(), out.display().to_string()];
        if keep {
            args.push("--keep-tab".into());
        }
        let stopped = std::cell::Cell::new(false);
        let launch = json!({"id":"sa-1", "name":"check", "window_id":"w1", "block_id":"b1", "started_at":1234, "cursor":7});
        let mut current = launch.clone();
        current["state"] = json!("done");
        current["answers"] = json!(7);
        current["running"] = json!(true);
        current["waiting_on"] = json!("someone");
        current["background_shells"] = json!([]);
        current.as_object_mut().unwrap().extend(status.as_object().unwrap().clone());
        let request = |op: &str, args: Vec<String>, obj: Option<Value>| {
            let data = match op {
                "start" => launch.clone(),
                "status" => current.clone(),
                "stop" => {
                    assert!(args.is_empty());
                    assert_eq!(obj.unwrap(), json!({"finish_run":{"id":"sa-1","window_id":"w1","block_id":"b1","started_at":1234,"answers":7}}));
                    stopped.set(true);
                    json!({"ok":true})
                }
                _ => panic!("unexpected operation {op}"),
            };
            Response::ok(String::new(), data)
        };
        let result = |_: Vec<String>, _: Option<u64>| {
            let state = if event == "unanswered" { "idle" } else { event };
            let text = (state != "idle").then_some("Which port should I check?");
            Response::ok(
                String::new(),
                json!({
                    "id":"sa-1", "window_id":"w1", "block_id":"b1", "cursor":8, "answers":if event == "unanswered" { 6 } else { 7 },
                    "event":state, "state":state, "last_message":text
                }),
            )
        };
        let code = one_shot(args, &request, &result);
        let written = if out.exists() { std::fs::read_to_string(out).unwrap() } else { String::new() };
        (code, stopped.get(), written)
    }

    #[test]
    fn run_returns_the_answer_without_stopping_a_background_job() {
        let reply = "Which port should I check?";
        for status in [json!({"waiting_on":"own_run"}), json!({"own_tasks":1}), json!({"background_shells":[{"kind":"task"}]}), json!({"state":"working"})] {
            assert_eq!(run_with_status("done", status.clone(), false), (0, false, reply.into()), "{status}");
        }
        assert_eq!(run_with_status("done", json!({}), false), (0, true, reply.into()));
        assert_eq!(run_with_status("done", json!({}), true), (0, false, reply.into()));
    }

    #[test]
    fn run_leaves_a_server_or_job_open_even_when_the_turn_fails() {
        let server = json!({"background_shells":[{"kind":"dev_server"}]});
        assert_eq!(run_with_status("done", server.clone(), false), (0, false, "Which port should I check?".into()));
        for job in [server, json!({"waiting_on":"own_run"})] {
            assert_eq!(run_with_status("idle", job.clone(), false), (1, false, String::new()));
            assert_eq!(run_with_status("error", job.clone(), false), (1, false, "Which port should I check?".into()));
            assert_eq!(run_with_status("unanswered", job, false), (1, false, String::new()));
        }
    }

    #[test]
    fn run_keeps_a_late_chooser_and_never_stops_a_replacement() {
        let reply = "Which port should I check?";
        for state in ["waiting_question", "waiting_approval"] {
            let job = json!({"waiting_on":"own_run"});
            assert_eq!(run_with_status(state, job, false), (3, false, reply.into()));
            let late = json!({"state":state, "waiting_on":"own_run"});
            assert_eq!(run_with_status("done", late, false), (3, false, reply.into()), "{state}");
        }
        for changed in
            [json!({"id":"sa-2"}), json!({"block_id":"b2"}), json!({"window_id":"w2"}), json!({"started_at":1235}), json!({"answers":9, "state":"waiting_question"}), json!({"background_shells":null})]
        {
            assert_eq!(run_with_status("done", changed.clone(), false), (0, false, reply.into()), "{changed}");
        }
    }

    /// A turn's wait asked of a service from before watcher labels: refused
    /// the option, asked again without it, once; refused for anything else,
    /// told that, never asked again (Astra, round 2).
    #[test]
    fn a_turn_wait_is_asked_again_without_a_label_its_service_doesnt_know() {
        let asked = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let refusing = |why: &'static str| {
            let asked = &asked;
            move |r: &Request| {
                asked.borrow_mut().push(r.args.clone());
                if r.args.iter().any(|a| a == "--watcher") {
                    Response { ok: false, stdout: String::new(), stderr: format!("olo agent watch: {why}\n"), code: 2, data: Value::Null }
                } else {
                    Response::ok(String::new(), serde_json::json!({ "ok": true }))
                }
            }
        };
        let base = Request { proto: PROTO, op: "watch".into(), ..Default::default() };
        let args = vec!["sa-1".to_owned(), "--since".to_owned(), "4".to_owned()];
        let old = refusing("unknown watch option `--watcher`");
        let answer = turn_watch(&old, &base, args.clone(), Some(4), "turn-1-ab");
        assert!(answer.ok, "{answer:?}");
        assert_eq!(*asked.borrow(), [[args.clone(), vec!["--watcher".to_owned(), "turn-1-ab".to_owned()]].concat(), args.clone()], "asked with its label, then without");
        asked.borrow_mut().clear();
        let other = refusing("no child `sa-1`");
        let answer = turn_watch(&other, &base, args.clone(), Some(4), "turn-1-ab");
        assert!(!answer.ok && asked.borrow().len() == 1, "a refusal of something else is said, never asked again: {answer:?}");
    }

    /// No request waits for ever on a service that took it: its time
    /// is its own (a watch's) or two minutes, and when it passes the
    /// command says so. (Tried with a service that takes a request,
    /// says so, and never answers.)
    #[test]
    fn a_request_the_service_never_answers_ends() {
        let watch = |args: &[&str]| Request { proto: PROTO, op: "watch".into(), args: args.iter().map(|a| (*a).to_owned()).collect(), ..Default::default() };
        assert_eq!(answer_within(&watch(&["worker", "--timeout", "40", "--json"])), Duration::from_secs(70));
        assert_eq!(answer_within(&watch(&["worker", "--timeout=90s"])), Duration::from_secs(120));
        assert_eq!(answer_within(&watch(&["--all"])), Duration::from_secs(630), "a watch that names no time has the service's ten minutes");
        assert_eq!(answer_within(&Request { proto: PROTO, op: "watch".into(), obj: Some(serde_json::json!({ "timeout": 15 })), ..Default::default() }), Duration::from_secs(45));
        assert_eq!(answer_within(&Request { proto: PROTO, op: "start".into(), ..Default::default() }), Duration::from_secs(120));

        let (_fixture, dir) = crate::scratch::new("agent-client-test");
        let sock = dir.join("sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // It takes the request (its mark: an empty line) and says no more, the connection kept open.
        let service = std::thread::spawn(move || {
            let (mut asked, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(asked.try_clone().unwrap()).read_line(&mut line).unwrap();
            asked.write_all(b"\n").unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            line
        });
        let began = Instant::now();
        let got = exchange_within(UnixStream::connect(&sock).unwrap(), &watch(&["worker", "--timeout", "40"]), Duration::from_millis(300));
        assert!(matches!(got, Asked::Late(_)) && began.elapsed() < Duration::from_millis(1200), "after {:?}", began.elapsed());
        assert!(service.join().unwrap().contains("\"watch\""));
    }

    #[test]
    fn inherited_separates_bridge_and_non_bridge_path_dirs() {
        let (_fixture, dir) = crate::scratch::new("client-path-test");
        let real_bridge = dir.join("fake-home/.olo/rex/bin");
        let symlink_bridge = dir.join("alias-bin");
        let sdk_real_bin = dir.join("opt/sdk/bin");
        let sdk_cur = dir.join("opt/sdk/current");
        let work_tools = dir.join("work/tools");
        let work_wrong_bin = dir.join("work/missing-bin");
        std::fs::create_dir_all(&real_bridge).unwrap();
        std::fs::create_dir_all(&sdk_real_bin).unwrap();
        std::fs::create_dir_all(&sdk_cur).unwrap();
        std::fs::create_dir_all(&work_wrong_bin).unwrap();
        std::os::unix::fs::symlink(&real_bridge, &symlink_bridge).unwrap();
        std::os::unix::fs::symlink(&sdk_cur, &work_tools).unwrap();
        let symlink_dotdot_bin = work_tools.join("../bin");
        let symlink_missing_dotdot = work_tools.join("../missing-bin");

        let path_val = format!(
            "/home/u/.local/bin:/home/u/.local/state/olo/rex-commands/./sub/..:{}:{}:{}:rel/tools:.:.olo/rex/bin:/home/u/.cargo/bin:/usr/bin:/home/u/.local/bin",
            symlink_bridge.display(),
            symlink_dotdot_bin.display(),
            symlink_missing_dotdot.display()
        );
        let got = inherited_from_in(Some(Path::new("/home/u")), |name| match name {
            "SSH_AUTH_SOCK" => Some("/run/ssh.sock".into()),
            "BROWSER" => Some("/usr/bin/browser".into()),
            "PATH" => Some(path_val.clone()),
            _ => None,
        });
        assert!(is_bridge_path_dir("/home/u/.local/state/olo/rex-commands"));
        assert!(is_bridge_path_dir("/home/u/.local/state/olo/rex-commands/./sub/.."));
        assert!(is_bridge_path_dir("/home/u/.olo/rex/bin/"));
        assert!(is_bridge_path_dir(&symlink_bridge.to_string_lossy()), "symlink to bridge dir must be detected");
        assert!(!is_bridge_path_dir("/home/u/.local/bin"));

        let canon_bridge = std::fs::canonicalize(&real_bridge).unwrap().to_string_lossy().into_owned();
        let canon_sdk_bin = std::fs::canonicalize(&sdk_real_bin).unwrap().to_string_lossy().into_owned();
        let raw_missing_dotdot = symlink_missing_dotdot.to_string_lossy().into_owned();
        // Exact caller PATH order is preserved across PATH_EXTRA and PATH_PREPEND,
        // bare `.` is dropped, relative dirs are resolved against caller cwd,
        // existing `/work/tools/../bin` resolves through the real symlink target to `/opt/sdk/bin` (A32),
        // non-existent `/work/tools/../missing-bin` is kept verbatim (NEVER collapsed to existing `/work/missing-bin`!),
        // and both lexical `..` and symlink bridge aliases classify as PATH_PREPEND!
        let path_entries: Vec<(&str, &str)> = got.iter().filter(|(k, _)| k == "PATH_PREPEND" || k == "PATH_EXTRA").map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            path_entries,
            vec![
                ("PATH_EXTRA", "/home/u/.local/bin"),
                ("PATH_PREPEND", "/home/u/.local/state/olo/rex-commands/./sub/.."),
                ("PATH_PREPEND", canon_bridge.as_str()),
                ("PATH_EXTRA", canon_sdk_bin.as_str()),
                ("PATH_EXTRA", raw_missing_dotdot.as_str()),
                ("PATH_EXTRA", "/home/u/rel/tools"),
                ("PATH_PREPEND", "/home/u/.olo/rex/bin"),
                ("PATH_EXTRA", "/home/u/.cargo/bin"),
                ("PATH_EXTRA", "/usr/bin"),
            ]
        );
        assert!(!path_entries.iter().any(|(_, v)| *v == work_wrong_bin.to_string_lossy()), "Neon #7/Astra #24: unresolved symlink/.. must never collapse to existing sibling dir");

        // Neon #5 / Astra #26: `wait_for_handover_socket` breaks immediately on different
        // peer PID even when inode is unchanged (or prev_id is None), and `classify_follow_after_blank`
        // reports held-incumbent refusal without waiting!
        let sock_path = dir.join("probe.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let same_inode = socket_identity(&sock_path);
        let t0 = Instant::now();
        wait_for_handover_socket(&sock_path, same_inode, Some(i32::MAX - 1));
        assert!(t0.elapsed() < Duration::from_secs(2), "wait_for_handover_socket stalled despite different peer PID");
        let t1 = Instant::now();
        wait_for_handover_socket(&sock_path, None, Some(i32::MAX - 1));
        assert!(t1.elapsed() < Duration::from_secs(2), "wait_for_handover_socket stalled with prev_id=None");
        drop(listener);
        let held_line = serde_json::to_string(&Response { ok: false, stdout: String::new(), stderr: "held\n".into(), code: 75, data: json!({ "held": true }) }).unwrap();
        assert!(matches!(classify_follow_after_blank(Some(Ok(held_line))), FollowPreamble::Refused(r) if r.code == 75));
        let ho_line = serde_json::to_string(&Response { ok: false, stdout: String::new(), stderr: String::new(), code: 75, data: json!({ "handover": true }) }).unwrap();
        assert!(matches!(classify_follow_after_blank(Some(Ok(ho_line))), FollowPreamble::Handover));

    }

    #[test]
    fn test_only_service_env_vars_are_gated_on_isolated_agents_dir() {
        let prod = service_env_from(|k| match k {
            "HOME" => Some("/home/u".into()),
            "OLO_REX_AGENTS_TEST_WRITER_DELAY_MS" => Some("5000".into()),
            "OLO_REX_AGENTS_TEST_START_HOLD_MS" => Some("3000".into()),
            "OLO_REX_AGENTS_TEST_MIND_HOLD_MS" => Some("2000".into()),
            "OLO_REX_AGENTS_TEST_WRITER_BARRIER" => Some("/var/tmp/b".into()),
            "OLO_REX_AGENTS_TEST_DRAIN_MS" => Some("500".into()),
            _ => None,
        });
        assert!(prod.iter().any(|(k, _)| *k == "HOME"));
        assert!(!prod.iter().any(|(k, _)| k.starts_with("OLO_REX_AGENTS_TEST_")), "live service must not inherit test env vars: {prod:?}");

        // Relative OLO_REX_AGENTS_DIR is ignored by Paths::of -> must NOT unlock test env vars!
        let rel = service_env_from(|k| match k {
            "HOME" => Some("/home/u".into()),
            "OLO_REX_AGENTS_DIR" => Some("relative/agents".into()),
            "OLO_REX_AGENTS_TEST_WRITER_DELAY_MS" => Some("5000".into()),
            "OLO_REX_AGENTS_TEST_DRAIN_MS" => Some("500".into()),
            _ => None,
        });
        assert!(!rel.iter().any(|(k, _)| k.starts_with("OLO_REX_AGENTS_TEST_")), "relative OLO_REX_AGENTS_DIR must not unlock test env vars: {rel:?}");

        let isolated = service_env_from(|k| match k {
            "HOME" => Some("/var/tmp/h".into()),
            "OLO_REX_AGENTS_DIR" => Some("/var/tmp/agents".into()),
            "OLO_REX_AGENTS_TEST_WRITER_DELAY_MS" => Some("900".into()),
            "OLO_REX_AGENTS_TEST_WRITER_BARRIER" => Some("/var/tmp/b".into()),
            "OLO_REX_AGENTS_TEST_DRAIN_MS" => Some("400".into()),
            _ => None,
        });
        assert!(isolated.iter().any(|(k, v)| *k == "OLO_REX_AGENTS_TEST_WRITER_DELAY_MS" && v == "900"));
        assert!(isolated.iter().any(|(k, v)| *k == "OLO_REX_AGENTS_TEST_WRITER_BARRIER" && v == "/var/tmp/b"));
        assert!(isolated.iter().any(|(k, v)| *k == "OLO_REX_AGENTS_TEST_DRAIN_MS" && v == "400"));
    }
}
