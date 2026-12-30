//! The files `oa send --attach` and `oa pin press --attach` put on a host for an agent. They
//! are put by the agent's name alone only where the daemon's status says it is from before
//! agents' ids. Where the id can't be told, nothing is put, and that nothing went is said.
//! What may stay in the agent's folder after a refusal is named, also where the daemon says it
//! took it away and lists it still. (Faults: a file for one agent put for the next of its
//! name; one left on the host, the person told only that the message didn't go.)

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use olo_armada_proto::files::{FILES_HEADER, FileAnswer, FileAsk, FileHeader, PastedFile};
use olo_armada_proto::{Request, ResponseData, RpcEnvelope, RpcReply};

#[path = "../src/test_dir.rs"]
mod test_dir;

/// What the stand-in daemon says when it is asked for something `oa` needs first.
#[derive(Clone, Copy, PartialEq)]
enum Says {
    It,
    Refused,
    /// The connection ends with no answer.
    Dropped,
    /// The agents, without the one that is to have the files.
    WithoutIt,
}

/// What becomes of a file it is asked to take away.
#[derive(Clone, Copy, PartialEq)]
enum Removal {
    Done,
    Refused,
    /// It says that it did, and lists the file still.
    SaidDone,
}

#[derive(Clone, Copy)]
struct Host {
    /// It knows agents by their ids.
    replies: bool,
    status: Says,
    pins: Says,
    agents: Says,
    removal: Removal,
}

const TODAYS: Host = Host { replies: true, status: Says::It, pins: Says::It, agents: Says::It, removal: Removal::Done };

/// The daemon at `sock` till it is told to stop. It puts every file it is given, refuses every
/// message and press, and tells what it was asked of them.
fn serve(sock: &std::path::Path, host: Host, stop: Arc<AtomicBool>) -> (std::thread::JoinHandle<()>, mpsc::Receiver<String>) {
    let listener = UnixListener::bind(sock).unwrap();
    let (told, heard) = mpsc::channel();
    let serving = std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let mut from = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if from.read_line(&mut line).is_err() {
                continue;
            }
            if let Some(header) = line.strip_prefix(FILES_HEADER) {
                let FileAsk::Put { handle, agent_id, name, size, .. } = serde_json::from_str::<FileHeader>(header).unwrap().ask else { continue };
                let mut say = |answer: FileAnswer| writeln!(stream, "{}", serde_json::to_string(&answer).unwrap()).unwrap();
                say(FileAnswer::go_on());
                std::io::copy(&mut from.take(size), &mut std::io::sink()).unwrap();
                told.send(format!("put {name} for {}", agent_id.as_deref().unwrap_or(&handle))).unwrap();
                say(FileAnswer { path: Some(format!("/state/files/{name}")), ..FileAnswer::go_on() });
                continue;
            }
            let RpcEnvelope { id, request, .. } = serde_json::from_str(&line).unwrap();
            let says = match request {
                Request::DaemonStatus => host.status,
                Request::PinList { .. } => host.pins,
                Request::AgentList { .. } => host.agents,
                _ => Says::It,
            };
            match says {
                Says::Refused => {
                    writeln!(stream, "{}", serde_json::to_string(&RpcReply::err(id, "io", "the disk is full")).unwrap()).unwrap();
                    continue;
                }
                Says::Dropped => continue,
                Says::It | Says::WithoutIt => {}
            }
            let agent = serde_json::json!({ "agent_id": "id-b-1", "handle": "b-1", "tree_id": "t", "cli": "claude", "cwd": "/srv/site", "state": { "kind": "idle" }, "updated_at": 0 });
            let reply = match request {
                Request::DaemonStatus => {
                    let status = serde_json::json!({
                        "version": "0.9", "protocol_version": 1, "pid": 1, "user": "dana", "home": "/home/dana", "uptime_secs": 1,
                        "trees": 1, "live_agents": 1, "connected_users": 0, "pins": 9, "pin_attach": 1, "message_files": true, "replies": host.replies
                    });
                    RpcReply::ok(id, ResponseData::DaemonStatus(serde_json::from_value(status).unwrap()))
                }
                Request::AgentList { .. } => RpcReply::ok(id, ResponseData::Agents(if says == Says::It { vec![serde_json::from_value(agent).unwrap()] } else { Vec::new() })),
                Request::PinList { .. } => {
                    let view = serde_json::json!({ "type": "column", "children": [{ "type": "attach", "id": "shot" }, { "type": "button", "label": "Send", "action": "send" }] });
                    let pin = serde_json::json!({ "tree_id": "t", "name": "bug", "title": "Bug", "owner": "b-1", "view": view, "created_at": 0, "updated_at": 0, "data_updated_at": 0 });
                    RpcReply::ok(id, ResponseData::Pins(vec![serde_json::from_value(pin).unwrap()]))
                }
                Request::PastedRemove { names, all, .. } => {
                    told.send(if all { "remove all".into() } else { format!("remove {}", names.join(" ")) }).unwrap();
                    let pasted = |names: Vec<String>| ResponseData::Pasted { files: names.into_iter().map(|name| PastedFile { name, size: 9, at_ms: 0 }).collect(), retention_days: 30 };
                    match host.removal {
                        Removal::Done => RpcReply::ok(id, pasted(vec!["another.txt".into()])),
                        Removal::Refused => RpcReply::err(id, "io", "the disk is read-only"),
                        Removal::SaidDone => RpcReply::ok(id, pasted(names)),
                    }
                }
                Request::Send { .. } | Request::PinAction { .. } => {
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let params = &frame["request"]["params"];
                    let recipient = if let Some(selector) = params.get("selector") {
                        selector.get("agent_id")
                    } else {
                        if host.replies && params["expected_created_at"] != 0 {
                            told.send("pin creation time changed".into()).unwrap();
                        }
                        params.get("owner_id")
                    };
                    told.send(match recipient {
                        Some(id) => format!("sent for {}", id.as_str().unwrap()),
                        None => "sent".into(),
                    })
                    .unwrap();
                    RpcReply::err(id, "io", "the disk is full")
                }
                _ => RpcReply::ok(id, ResponseData::Ok),
            };
            writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
        }
    });
    (serving, heard)
}

#[test]
fn files_are_put_for_a_known_agent_and_what_stays_is_named() {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = test_dir::TestDir::new("files-sent");
    for d in ["home", "state", "rt"] {
        std::fs::DirBuilder::new().mode(0o700).create(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("plan.txt"), "The plan.").unwrap();
    // `oa ARGS`, as a person's shell runs it: its exit code, what it said, and what `host` was
    // asked of files, messages and presses.
    let oa = |host: Host, args: &[&str]| {
        let sock = dir.join("d.sock");
        let _ = std::fs::remove_file(&sock);
        let stop = Arc::new(AtomicBool::new(false));
        let (serving, heard) = serve(&sock, host, stop.clone());
        let mut oa = Command::new(env!("CARGO_BIN_EXE_oa"));
        oa.args(args).current_dir(&*dir).env("HOME", dir.join("home")).env("OLO_ARMADA_STATE_DIR", dir.join("state")).env("OLO_ARMADA_SOCK", &sock).env("XDG_RUNTIME_DIR", dir.join("rt"));
        for k in ["OLO_ARMADA_AGENT", "OLO_ARMADA_TREE", "OLO_ARMADA_SESSION", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
            oa.env_remove(k);
        }
        let out = oa.output().unwrap();
        stop.store(true, Ordering::SeqCst);
        UnixStream::connect(&sock).unwrap();
        serving.join().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned(), heard.try_iter().collect::<Vec<_>>())
    };
    for invalid in [&["--rm", "first", "--draft", "last"][..], &["--all", "first"], &["--rm", "first", "--all"], &["--rm", "--"]] {
        let args = [&["file", "pasted", "t", "b-1"][..], invalid].concat();
        let (code, said, asked) = oa(TODAYS, &args);
        assert!(code == Some(2) && !said.is_empty() && asked.is_empty(), "{args:?}: {code:?}, {said}, {asked:?}");
    }
    for (tail, expected) in [(&["--rm", "first", "last"][..], "remove first last"), (&["--all"], "remove all"), (&["--rm", "--", "--all", "--json", "last"], "remove --all --json last")] {
        let args = [&["file", "pasted", "t", "b-1"][..], tail].concat();
        let (code, said, asked) = oa(TODAYS, &args);
        assert!(code == Some(0) && asked == [expected], "{args:?}: {code:?}, {said}, {asked:?}");
    }
    let message = ["send", "t", "b-1", "The plan is here.", "--attach", "plan.txt"];
    let press = ["pin", "press", "t", "bug", "send", "--attach", "shot=plan.txt"];
    let stays = "still be in b-1's folder: plan.txt.";
    for args in [&message[..], &press[..]] {
        let verb = args[0];
        let mut unsaid = vec![
            (Host { status: Says::Refused, ..TODAYS }, "the disk is full"),
            (Host { status: Says::Dropped, ..TODAYS }, "say its status"),
            (Host { agents: Says::Refused, ..TODAYS }, "the disk is full"),
            (Host { agents: Says::Dropped, ..TODAYS }, "which agents the project has"),
            (Host { agents: Says::WithoutIt, ..TODAYS }, "no agent `b-1`"),
        ];
        if verb == "pin" {
            unsaid.extend([(Host { pins: Says::Refused, ..TODAYS }, "the disk is full"), (Host { pins: Says::Dropped, ..TODAYS }, "which pins the project has")]);
        }
        for (host, why) in unsaid {
            let (code, said, asked) = oa(host, args);
            assert!(asked.is_empty(), "oa {verb} ({why}): {asked:?}");
            assert!(code == Some(1) && said.contains(why) && said.contains("Nothing was sent."), "oa {verb}: {code:?} {said}");
        }

        // (One of two files isn't there: the first was put before that is known.)
        let gone = if verb == "send" { "gone.txt" } else { "shot=gone.txt" };
        let both = [args, &["--attach", gone]].concat();
        let older = Host { replies: false, ..TODAYS };
        let (code, said, asked) = oa(older, &both);
        assert!(code == Some(1) && said.contains("gone.txt") && said.contains(stays), "oa {verb}: {code:?} {said}");
        assert_eq!(asked, ["put plan.txt for b-1"], "oa {verb}: taken away by the name alone");
        let (code, said, asked) = oa(older, args);
        assert!(code == Some(1) && said.contains("the disk is full") && said.contains(stays), "oa {verb}: {code:?} {said}");
        assert_eq!(asked, ["put plan.txt for b-1", "sent"], "oa {verb}: taken away by the name alone");

        for (removal, stay) in [(Removal::Done, false), (Removal::Refused, true), (Removal::SaidDone, true)] {
            for (args, sent) in [(&both[..], None), (args, Some("sent for id-b-1"))] {
                let (code, said, asked) = oa(Host { removal, ..TODAYS }, args);
                assert!(code == Some(1) && said.contains(stays) == stay, "oa {verb}, its file there still: {stay}: {code:?} {said}");
                assert_eq!(asked, [Some("put plan.txt for id-b-1"), sent, Some("remove plan.txt")].into_iter().flatten().collect::<Vec<_>>());
            }
        }
    }
}
