//! What `oa pin` says when it can't tell what its daemon can do (request 109). Each verb that
//! asks the daemon's status first (`set --kind`, `kinds`, `kind`, `collapse --section`,
//! `answer --working`, `press --attach`, `source`), its status refused: the refusal's own code
//! and words, and nothing more asked. Before, a refused status read as a daemon with no kinds
//! of pin, and `oa pin set --kind` said "older than kinds of pin" of a daemon that has them.
//! A daemon one level older than a word of work (`oa pin answer --working`) is sent none: it
//! would keep the word as the press's answer. One that has it is sent it. So with where a pin
//! sits on the board, which goes with the pin's set; and what `oa pin comments` marks read.

use std::io::{BufRead as _, Write as _};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::sync::mpsc;

use olo_armada_proto::pin_board::{PinArrange, PinAt, PinBandAsk, PinComment, PinCommentAsk, PinCommentsWhich, PinThreadFull, PinThreads, Reader};
use olo_armada_proto::{PINS_BOARD, PINS_COMMENTS, Request, ResponseData, RpcEnvelope, RpcReply};

#[path = "../src/test_dir.rs"]
mod test_dir;

/// How the stub daemon answers a request for its status.
#[derive(Clone, Copy)]
enum Status {
    /// Refused, in a code and words of its own.
    Refused,
    /// Answered, its pins at this level.
    At(u32),
}

const REFUSED_CODE: &str = "forbidden";
const REFUSED_WHY: &str = "this socket answers its agent’s processes alone";

/// A daemon at `sock` answering its status as `status` and every other request "ok", which
/// tells each request it is asked (its JSON line).
fn stub(sock: &std::path::Path, status: Status) -> mpsc::Receiver<String> {
    let listener = UnixListener::bind(sock).unwrap();
    let (told, heard) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            if std::io::BufReader::new(&stream).read_line(&mut line).is_err() {
                continue;
            }
            let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
            let reply = match (&env.request, status) {
                (Request::DaemonStatus, Status::Refused) => RpcReply::err(env.id, REFUSED_CODE, REFUSED_WHY),
                (Request::DaemonStatus, Status::At(pins)) => {
                    let status = serde_json::json!({
                        "version": "0.9", "protocol_version": 1, "pid": 1, "user": "dana", "home": "/home/dana", "uptime_secs": 1,
                        "trees": 1, "live_agents": 1, "connected_users": 0, "pins": pins, "pin_kinds": 9, "pin_sources": 1, "pin_attach": 1
                    });
                    RpcReply::ok(env.id, ResponseData::DaemonStatus(serde_json::from_value(status).unwrap()))
                }
                (Request::WhoAmI { .. }, _) => RpcReply::ok(env.id, ResponseData::WhoAmI { agent: None, is_fork: false, read_only: false }),
                (Request::PinAttention { why: Some(_), .. }, _) => RpcReply::err(env.id, "pin_forbidden", "An agent can ask a person to look at the pin."),
                (Request::PinComments { .. }, _) => RpcReply::ok(env.id, ResponseData::PinComments(new_for_dana())),
                (Request::PinComment { tree_id, name, .. }, _) if tree_id == "full" && name == "plan" => RpcReply::err(env.id, "internal", "the disk is full"),
                (Request::PinList { .. }, _) => RpcReply::ok(env.id, ResponseData::Pins(Vec::new())),
                _ => RpcReply { id: env.id, ok: true, error: None, error_code: None, data: None },
            };
            let _ = told.send(line.trim_end().to_owned());
            let _ = (&stream).write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes());
        }
    });
    heard
}

/// Two threads as the stub gives them to Dana, who has read the first comment of each and wrote
/// its third.
fn new_for_dana() -> PinThreads {
    let comment = |id: u64, by: &str| PinComment { id, by: by.into(), role: "person".into(), text: format!("Words {id}"), at: 1, edited: None, deleted: None, rev: None, receipts: Vec::new() };
    let reader = Reader::Person("dana".into());
    let comments = [(1, "bo"), (2, "bo"), (3, "dana")].map(|(id, by)| comment(id, by)).to_vec();
    let thread = |pin: &str, title: &str| PinThreadFull { pin: pin.into(), title: title.into(), comments: comments.clone(), resolved: None, seen: [(reader.key(), 1)].into() };
    PinThreads { said: 1, threads: vec![thread("plan", "Plan"), thread("notes", "Notes")], reader: Some(reader) }
}

/// `oa ARGS` asking the daemon at `sock`, as a person's shell would: its exit code, what it
/// said on stderr, and what it printed.
fn oa(dir: &std::path::Path, sock: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut oa = Command::new(env!("CARGO_BIN_EXE_oa"));
    oa.args(args).env("HOME", dir.join("home")).env("OLO_ARMADA_STATE_DIR", dir.join("state")).env("OLO_ARMADA_SOCK", sock).env("XDG_RUNTIME_DIR", dir.join("rt"));
    for k in ["OLO_ARMADA_AGENT", "OLO_ARMADA_TREE", "OLO_ARMADA_SESSION", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
        oa.env_remove(k);
    }
    let out = oa.output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned(), String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A folder of this test's own, with the homes `oa` is given in it.
fn rig(name: &str) -> test_dir::TestDir {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = test_dir::TestDir::new(name);
    for d in ["home", "state", "rt"] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d)).unwrap();
    }
    dir
}

/// Where a pin sits on the board goes with the rest of its set, in the one request that is
/// answered once, to a daemon that keeps it; `oa pin look` takes none of it. `oa pin comments
/// --new --json` prints the comments new to whoever asks and marks read to the last of them.
/// (Faults: the pin set, then its place refused, or two answers printed; a daemon older than
/// the board setting the rest and saying nothing of its place; `--hue=teal` left out of a set
/// that said it was done; `oa pin look … --first` moving the pin; a person's `--new --json`
/// giving the same comments each time, with their own and those they had read among them; a
/// comment written meanwhile marked read; a thread that couldn't be marked read said by nothing,
/// and its comments printed again each time; the words of every comment of the project sent to
/// `oa pin find`, which shows none.)
#[test]
fn a_pins_place_goes_with_its_set_and_comments_are_read_as_far_as_printed() {
    let dir = rig("pin-board");
    let asked = |level: u32, args: &[&str]| {
        let sock = dir.join(format!("{level}.sock"));
        let _ = std::fs::remove_file(&sock);
        let heard = stub(&sock, Status::At(level));
        let answer = oa(&dir, &sock, args);
        let asked: Vec<Request> = heard.try_iter().map(|line| serde_json::from_str::<RpcEnvelope>(&line).unwrap().request).filter(|r| !matches!(r, Request::DaemonStatus)).collect();
        (answer, asked)
    };
    let ((code, _, _), sent) = asked(PINS_BOARD, &["pin", "set", "t", "plan", "--title", "New", "--attention", "Review the plan"]);
    assert_eq!(code, Some(1));
    assert!(!sent.iter().any(|r| matches!(r, Request::PinSet { .. })), "the refused request changed the title");
    let set = ["pin", "set", "t", "plan", "--title", "New", "--band", "This Week", "--first"];
    let ((code, said, _), sent) = asked(PINS_BOARD - 1, &set);
    assert!(code == Some(1) && said.contains("older than bands") && sent.is_empty(), "{said}: {sent:?}");
    let ((code, said, _), sent) = asked(PINS_BOARD, &set);
    assert_eq!(code, Some(0), "{said}");
    let [Request::PinSet { title: Some(title), board: Some(board), .. }] = sent.as_slice() else { panic!("not one set: {sent:?}") };
    assert_eq!((title.as_str(), board.band.as_deref(), &board.at), ("New", Some("This Week"), &Some(PinAt::First)));
    // Each option of the board with its value after `=`, too; one that can't be read stops the
    // whole set, before its title is changed.
    for (place, at) in [("--before=notes", PinAt::Before("notes".into())), ("--after=notes", PinAt::After("notes".into()))] {
        let ((code, said, _), sent) = asked(PINS_BOARD, &["pin", "set", "t", "plan", "--title", "New", "--emphasis=strong", "--hue=teal", "--density=compact", "--band=This Week", place]);
        let [Request::PinSet { board: Some(board), .. }] = sent.as_slice() else { panic!("{place}: {code:?} {said} {sent:?}") };
        let want = PinArrange { band: Some("This Week".into()), at: Some(at), emphasis: Some("strong".into()), hue: Some("teal".into()), density: Some("compact".into()) };
        assert_eq!(**board, want, "{place}");
    }
    for wrong in ["--first=yes", "--last=", "--by-date=no", "--hue=", "--before=", "--frist", "--densiy=compact", "--attenton"] {
        let ((code, said, _), sent) = asked(PINS_BOARD, &["pin", "set", "t", "plan", "--title", "New", wrong]);
        assert!(code == Some(2) && said.contains(wrong.split('=').next().unwrap()) && sent.is_empty(), "{wrong}: {code:?} {said}: {sent:?}");
    }
    let ((code, said, _), sent) = asked(PINS_BOARD, &["pin", "look", "t", "plan", "--first"]);
    assert!(code == Some(2) && said.contains("--first goes with oa pin set") && sent.is_empty(), "{said}: {sent:?}");

    let ((code, said, printed), sent) = asked(PINS_COMMENTS, &["pin", "comments", "t", "--new", "--json"]);
    assert_eq!(code, Some(0), "{said}");
    let printed: Vec<PinThreadFull> = serde_json::from_str(&printed).unwrap();
    assert_eq!(printed[0].comments.iter().map(|c| c.id).collect::<Vec<_>>(), [2]);
    let read = |sent: &[Request]| -> Vec<(String, PinCommentAsk)> {
        sent.iter().filter_map(|r| if let Request::PinComment { name, ask, .. } = r { Some((name.clone(), ask.clone())) } else { None }).collect()
    };
    let both = ["plan", "notes"].map(|name| (name.to_owned(), PinCommentAsk::Read { to: Some(2) }));
    assert_eq!(read(&sent), both);
    // (The first can't be marked: that is said, and the other is marked all the same.)
    let ((code, said, printed), sent) = asked(PINS_COMMENTS, &["pin", "comments", "full", "--new"]);
    assert!(code == Some(1) && said.contains("plan") && said.contains("the disk is full") && printed.contains("Words 2"), "{said}: {printed}");
    assert_eq!(read(&sent), both);

    // What shows no comment asks for none: who is asking, at most.
    let threads =
        |args: &[&str]| -> Vec<PinCommentsWhich> { asked(PINS_COMMENTS, args).1.into_iter().filter_map(|r| if let Request::PinComments { which, .. } = r { Some(which) } else { None }).collect() };
    assert_eq!(threads(&["pin", "find", "t", "friday"]), []);
    assert_eq!(threads(&["pin", "outline", "t"]), [PinCommentsWhich::Reader]);
}

/// A band may be called anything a person can type, `--draft` too, and is named so wherever a
/// band is; an option in a band's place isn't one. (Faults: a band a person renamed to
/// `--draft` that no agent could put a pin in, rename back or remove; `oa pin set … --band
/// --first` making a band's name of the place.)
#[test]
fn a_band_whose_name_begins_with_dashes_is_named_like_any_other() {
    let dir = rig("pin-band-name");
    let sock = dir.join("d.sock");
    let heard = stub(&sock, Status::At(PINS_BOARD));
    let asked = |args: &[&str]| {
        let (code, said, _) = oa(&dir, &sock, args);
        let asked: Vec<Request> = heard.try_iter().map(|line| serde_json::from_str::<RpcEnvelope>(&line).unwrap().request).filter(|r| !matches!(r, Request::DaemonStatus)).collect();
        (code, said, asked)
    };
    let bands = |args: &[&str]| match asked(args) {
        (Some(0), _, asked) => match asked.as_slice() {
            [Request::PinBands { ask, .. }] => ask.clone(),
            other => panic!("{args:?}: {other:?}"),
        },
        (code, said, _) => panic!("{args:?}: {code:?} {said}"),
    };
    let draft = || "--draft".to_owned();
    assert_eq!(bands(&["pin", "band", "rename", "t", "--draft", "Ready"]), PinBandAsk::Rename { name: draft(), to: "Ready".into() });
    assert_eq!(bands(&["pin", "band", "rm", "t", "--draft"]), PinBandAsk::Remove { name: draft() });
    assert_eq!(bands(&["pin", "band", "add", "t", "--later", "--after", "--draft", "--folded"]), PinBandAsk::Add { name: "--later".into(), before: None, after: Some(draft()), folded: true });
    for args in [&["pin", "set", "t", "plan", "--band", "--draft", "--first"][..], &["pin", "set", "t", "plan", "--band=--draft", "--first"]] {
        let (code, said, sent) = asked(args);
        let [Request::PinSet { board: Some(board), .. }] = sent.as_slice() else { panic!("{args:?}: {code:?} {said} {sent:?}") };
        assert_eq!((board.band.as_deref(), &board.at), (Some("--draft"), &Some(PinAt::First)), "{args:?}");
    }
    for args in [&["pin", "set", "t", "plan", "--band", "--first"][..], &["pin", "band", "add", "t", "--folded"]] {
        let (code, _, sent) = asked(args);
        assert!(code == Some(2) && sent.is_empty(), "{args:?}: {code:?} {sent:?}");
    }
}

#[test]
fn a_refused_status_is_said_in_its_own_words_and_a_word_of_work_goes_only_to_a_daemon_that_has_it() {
    let dir = rig("pin-status");
    std::fs::write(dir.join("shot.png"), b"png").unwrap();
    let shot = format!("shot={}", dir.join("shot.png").display());

    // Refused: its own words, each verb; never "older", and nothing else asked.
    let sock = dir.join("refusing.sock");
    let heard = stub(&sock, Status::Refused);
    let verbs: [&[&str]; 7] = [
        &["pin", "set", "t", "release", "--kind", "progress", "--data", r#"{"steps":[]}"#],
        &["pin", "kinds"],
        &["pin", "kind", "decision"],
        &["pin", "collapse", "t", "release", "--section", "tests"],
        &["pin", "answer", "t", "release", "--working", "Building the release"],
        &["pin", "press", "t", "bug", "send", "--attach", &shot],
        &["pin", "source", "t", "release"],
    ];
    for args in verbs {
        let (code, said, _) = oa(&dir, &sock, args);
        let asked = || args.join(" ");
        assert_eq!(code, Some(1), "oa {}: said {said:?}", asked());
        assert!(said.contains(&format!("({REFUSED_CODE}): {REFUSED_WHY}")), "oa {}: not the refusal's words: {said:?}", asked());
        assert!(!said.contains("older"), "oa {}: a refusal said as an older daemon: {said:?}", asked());
        let told: Vec<String> = heard.try_iter().collect();
        assert!(told.len() == 1 && told[0].contains("daemon_status"), "oa {}: more than its status asked: {told:?}", asked());
    }

    // A word of work: refused in words by a daemon one level older, sent to one that has it.
    for (pins, sent) in [(olo_armada_proto::PINS_FEEDBACK - 1, false), (olo_armada_proto::PINS_FEEDBACK, true)] {
        let sock = dir.join(format!("at-{pins}.sock"));
        let heard = stub(&sock, Status::At(pins));
        let (code, said, _) = oa(&dir, &sock, &["pin", "answer", "t", "release", "--working", "Building the release", "--progress", "2/5"]);
        let told: Vec<String> = heard.try_iter().collect();
        let answers: Vec<&String> = told.iter().filter(|t| t.contains("pin_answer")).collect();
        if sent {
            assert_eq!(code, Some(0), "said {said:?}");
            assert!(answers.len() == 1 && answers[0].contains(r#""working":true"#) && answers[0].contains(r#""of":5"#), "{told:?}");
        } else {
            assert_eq!(code, Some(1), "said {said:?}");
            assert!(said.contains("older than a word of work on a press") && said.contains("Nothing was said"), "{said:?}");
            assert!(answers.is_empty(), "sent to a daemon older than it: {told:?}");
        }
    }
}
