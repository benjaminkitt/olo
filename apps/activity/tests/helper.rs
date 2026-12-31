//! Activity Monitor's full access, over its pipe: the program itself run as
//! `--helper`, the way polkit runs it as root.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_pid.rs"]
mod test_pid;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    os::unix::process::ExitStatusExt as _,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use olo_system::process::Id;
use serde_json::{Value, json};
use test_pid::{Numbers, let_go, waiting};

const HANG_GUARD: Duration = Duration::from_secs(75);
const REUSED: &str = "a_number_is_used_again";

/// A window showed a process, the password was given, and by then that one
/// had ended and another had its number: root leaves the other as it was,
/// whichever of the five things was asked. So it does with what an Activity
/// Monitor from before an upgrade asks, by the number alone, and with what
/// says no process at all. The process that is meant is changed.
#[test]
fn root_acts_on_the_process_that_was_shown() {
    test_pid::in_a_namespace(REUSED);
}

/// Not a test by itself: what the one above runs in a PID namespace. It does
/// nothing anywhere else.
#[test]
#[ignore = "a program another test starts"]
fn a_number_is_used_again() {
    let Some(numbers) = Numbers::here(REUSED) else { return };
    let home = test_dir::new("activity-helper-");
    let mut helper = Command::new(env!("CARGO_BIN_EXE_olo-activity"));
    for (name, folder) in [("HOME", ""), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "run")] {
        let folder = home.path().join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        helper.env(name, folder);
    }
    let mut helper = helper.arg("--helper").env("LANG", "C").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = helper.stdin.take().unwrap();
    let mut said = BufReader::new(helper.stdout.take().unwrap()).lines();
    // Its `kind` of answer to `question`.
    let mut answer = |question: Value, kind: &str| -> Value {
        writeln!(input, "{question}").unwrap();
        // (It says what it measures all the while.)
        let guard = Instant::now() + HANG_GUARD;
        loop {
            assert!(Instant::now() < guard, "hang guard waiting for the answer to {question}");
            let mut line: Value = serde_json::from_str(&said.next().expect("the helper went").unwrap()).unwrap();
            if let Some(answer) = line.get_mut(kind) {
                return answer.take();
            }
        }
    };
    let why = |result: &Value| result.pointer("/Err/message").map(|why| why.as_str().unwrap().to_owned());
    let actions = |process: Value, nice: i32, cpu: usize| {
        [
            ("Nice", json!({"nice": nice})),
            ("Affinity", json!({"cores": [cpu]})),
            ("Limit", json!({"resource": "nofile", "soft": 64, "hard": 128})),
            ("OomAdjust", json!({"value": 700})),
            ("Signal", json!({"signal": libc::SIGTERM})),
        ]
        .map(|(what, mut how)| {
            how.as_object_mut().unwrap().extend(process.as_object().unwrap().clone());
            json!({what: how})
        })
    };
    // What those change of a process, as the kernel says it.
    let state = |pid: i32| {
        let read = |file: &str| std::fs::read_to_string(format!("/proc/{pid}/{file}")).unwrap();
        let line = |text: &str, start: &str| text.lines().find(|l| l.starts_with(start)).unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        let stat = read("stat");
        let nice = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(16).unwrap().to_owned();
        [nice, line(&read("status"), "Cpus_allowed_list"), line(&read("limits"), "Max open files"), read("oom_score_adj").trim().to_owned()]
    };

    // What it answers to `action`: None when it is done, else why not.
    let mut ask = |action: Value| {
        let done = answer(json!({"Act": {"id": 7, "action": action}}), "Done");
        assert_eq!(done["id"], 7);
        why(&done["result"])
    };

    let shown = waiting();
    let id = Id::now(shown.id() as i32);
    assert_eq!(let_go(shown).code(), Some(0));
    let (next, start) = numbers.next_with(id.pid, id.start.unwrap());
    let cpu = olo_system::cores::affinity(next.id() as i32).unwrap()[0];
    let was = state(id.pid);
    for action in actions(json!(id), 7, cpu) {
        assert_eq!(ask(action.clone()).as_deref(), Some("The process has quit."), "{action}");
    }
    // (The number alone, no start at all, and numbers that are no process's:
    // to `kill`, 0 and -1 are many.)
    let mut unanswered = Vec::new();
    for process in [json!({"pid": id.pid}), json!({"pid": id.pid, "start": 0}), json!({"pid": 0, "start": 5}), json!({"pid": -1, "start": 5}), json!({"pid": -id.pid, "start": start})] {
        for action in actions(process, 7, cpu) {
            let why = ask(action.clone());
            if !why.as_deref().is_some_and(|why| why.contains("couldn’t be verified")) {
                unanswered.push(format!("{action}: {why:?}"));
            }
        }
    }
    assert!(unanswered.is_empty(), "not refused as what no process is: {unanswered:#?}");
    assert_eq!(state(id.pid), was, "the next process with the number was changed");
    assert_eq!(let_go(next).code(), Some(0), "it was signalled");

    let (meant, start) = numbers.next_with(id.pid, start);
    // The child inherits the runner's nice value. Even root in this
    // namespace may lack permission to raise the child's priority.
    let lower = (olo_system::priority::nice_of(meant.id()).unwrap() + 5).min(19);
    let cpu = olo_system::cores::affinity(meant.id() as i32).unwrap()[0];
    let [nice, affinity, limit, oom, end] = actions(json!(Id::new(id.pid, start)), lower, cpu);
    for action in [nice, affinity, limit, oom] {
        assert_eq!(ask(action.clone()), None, "{action}");
    }
    assert_eq!(state(id.pid), [lower.to_string().as_str(), format!("Cpus_allowed_list: {cpu}").as_str(), "Max open files 64 128 files", "700"]);
    assert_eq!(ask(end), None);
    // (An Activity Monitor from before an upgrade shows a process by its
    // number alone. It is still told of the one that has it.)
    let details = |process: Value| json!({"Inspect": process});
    assert_eq!(let_go(meant).signal(), Some(libc::SIGTERM));
    let me = std::process::id();
    assert_eq!(answer(details(json!({"pid": me})), "Details").pointer("/details/Ok/pid"), Some(&json!(me)));
    assert!(answer(details(json!({"pid": id.pid, "start": start})), "Details").pointer("/details/Err").is_some());

    // (Its input closed, it goes.)
    drop(input);
    assert_eq!(helper.wait().unwrap().code(), Some(0));
    numbers.done();
}
