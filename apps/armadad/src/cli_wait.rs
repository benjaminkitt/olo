//! `oa wait` and `oa last` (ARMADA-HOST-5): what `oa` says of a wait's answer, and how it
//! waits for one across a daemon's update.

use std::path::Path;
use std::time::{Duration, Instant};

use olo_armada_proto::{CallerContext, Happening, Request, ResponseData, RpcEnvelope, WAIT_DEFAULT_SECS, WAIT_MAX_SECS, WaitFor, Waited};

/// The exit code of a wait that timed out with nothing, as `timeout(1)`'s.
pub const TIMED_OUT: i32 = 124;

/// How long `oa` goes on asking for a daemon it lost mid-wait (one updating starts again).
const DAEMON_BACK_WITHIN: Duration = Duration::from_secs(60);

/// `oa wait`'s request, `req`, asked of the daemon at `sock` and answered: 0 with news,
/// [`TIMED_OUT`] with none in its time, 1 where it failed or ended early. A daemon that
/// goes away mid-wait (an update) is asked again for what is left of its time: nothing of
/// what it held was taken, its answer never written.
pub fn run(sock: &Path, caller: CallerContext, req: Request, json: bool) -> i32 {
    let Request::Wait { tree_id, handles, waits_for, timeout_secs, peek } = req else { return 2 };
    let held = if timeout_secs == 0 { WAIT_DEFAULT_SECS } else { timeout_secs.min(WAIT_MAX_SECS) };
    let until = Instant::now() + Duration::from_secs(held);
    let mut lost_at: Option<Instant> = None;
    let mut asked_once = false;
    loop {
        let left = if peek { 0 } else { until.saturating_duration_since(Instant::now()).as_secs().max(1) };
        let env = RpcEnvelope { id: 1, caller: caller.clone(), request: Request::Wait { tree_id: tree_id.clone(), handles: handles.clone(), waits_for: waits_for.clone(), timeout_secs: left, peek } };
        match crate::server::unix_rpc(sock, &env) {
            Ok(reply) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
                }
                if !reply.ok {
                    let code = reply.error_code.as_deref().unwrap_or("error");
                    let said = reply.error.as_deref().unwrap_or("unknown error");
                    if !json {
                        // (A daemon from before waits: it can't read the request.)
                        if code == "invalid_json" && said.contains("unknown variant") {
                            eprintln!("error: this host's olo-armadad is older than `oa wait`: update it (the app's \"Daemon update ready\"), or use `oa watch`");
                        } else {
                            eprintln!("error ({code}): {said}");
                        }
                    }
                    return 1;
                }
                return match reply.data {
                    Some(ResponseData::Waited(waited)) => {
                        if !json {
                            print_waited(&tree_id, &waited);
                        }
                        if waited.timed_out {
                            TIMED_OUT
                        } else if waited.ended.is_some() {
                            1
                        } else {
                            0
                        }
                    }
                    _ => {
                        if !json {
                            eprintln!("error: the daemon answered a wait with something else");
                        }
                        1
                    }
                };
            }
            Err(why) => {
                // (Never reached: said at once. Reached, then lost: asked again while it
                // comes back, within its time.)
                let never = !asked_once && why.starts_with("cannot connect");
                let lost = *lost_at.get_or_insert_with(Instant::now);
                if never || peek || Instant::now() >= until || lost.elapsed() >= DAEMON_BACK_WITHIN {
                    if Instant::now() >= until && !never {
                        if json {
                            println!("{}", serde_json::json!({ "ok": true, "data": { "kind": "waited", "data": Waited { timed_out: true, ..Waited::default() } } }));
                        } else {
                            println!("Nothing came within the wait's time.");
                        }
                        return TIMED_OUT;
                    }
                    eprintln!("error: {why}");
                    return 1;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        asked_once = true;
    }
}

/// `oa wait`'s words after `wait`: `TREE [HANDLE...] [--for turn,asking,exit|any]
/// [--timeout S] [--peek]`.
pub fn parse(words: &[String]) -> Result<Request, String> {
    const USAGE: &str = "usage: oa wait TREE [HANDLE...] [--for turn,asking,exit|any] [--timeout S] [--peek]";
    let (mut tree_id, mut handles, mut waits_for, mut timeout_secs, mut peek) = (None, Vec::new(), Vec::new(), 0, false);
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--for" => waits_for.extend(WaitFor::parse_list(words.next().ok_or("--for needs turn, asking, exit or any")?)?),
            "--timeout" => timeout_secs = seconds_of(words.next().ok_or("--timeout needs a time: 600, 90s, 10m, 2h")?)?,
            "--peek" => peek = true,
            w if w.starts_with("--") => return Err(format!("`{w}` isn’t an option of oa wait ({USAGE})")),
            w if tree_id.is_none() => tree_id = Some(w.to_owned()),
            w => handles.extend(w.split(',').filter(|h| !h.is_empty()).map(str::to_owned)),
        }
    }
    Ok(Request::Wait { tree_id: tree_id.ok_or(USAGE)?, handles, waits_for, timeout_secs, peek })
}

/// A time said as seconds, or with `s`, `m` or `h` after it.
fn seconds_of(said: &str) -> Result<u64, String> {
    let (number, unit) = match said.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => said.split_at(at),
        None => (said, "s"),
    };
    let n: u64 = number.parse().map_err(|_| format!("`{said}` isn’t a time: say 600, 90s, 10m or 2h"))?;
    match unit {
        "s" => Ok(n),
        "m" => Ok(n * 60),
        "h" => Ok(n * 3600),
        _ => Err(format!("`{said}` isn’t a time: say 600, 90s, 10m or 2h")),
    }
}

/// `oa watch --kind`'s names, as event kinds: one this build doesn't know is said, not
/// passed over (a filter that matched nothing waited its whole time).
pub fn kinds_of(names: &[String]) -> Result<Vec<olo_armada_proto::EventKind>, String> {
    names
        .iter()
        .map(|name| match serde_json::from_value::<olo_armada_proto::EventKind>(serde_json::Value::String(name.clone())) {
            Ok(olo_armada_proto::EventKind::Unknown) | Err(_) => Err(format!("`--kind {name}`: no such kind of event (agent_idle, approval_needed, agent_exited, …: the skill lists them)")),
            Ok(kind) => Ok(kind),
        })
        .collect()
}

/// When `ms` (since the epoch) was, as a clock in UTC.
fn clock(ms: i64) -> String {
    let s = (ms / 1000).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02} UTC", s / 3600, s / 60 % 60, s % 60)
}

/// A wait's answer, as a person (or an agent reading it) takes it in.
pub fn print_waited(tree: &str, waited: &Waited) {
    for (i, h) in waited.happenings.iter().enumerate() {
        if i > 0 {
            println!();
        }
        print_happening(tree, h);
    }
    if waited.more {
        println!("\n(More happened than one answer carries: wait again for the rest, given at once.)");
    }
    if let Some(why) = &waited.ended {
        println!("The wait ended: {why}.");
    }
    if waited.timed_out {
        println!("Nothing came within the wait's time (waited for {}).", waited.waited_on.join(", "));
        for rest in &waited.at_rest {
            println!("  {} has been at rest since {}, nothing new since you were given its last turn: does it owe work, or do you owe it an answer?", rest.handle, clock(rest.since_ms));
        }
    } else if waited.peek && waited.happenings.is_empty() {
        println!("Nothing new for you (waited for {}).", waited.waited_on.join(", "));
    }
}

/// One happening: who, what, when, its words whole, a box's choices and how to answer it.
pub fn print_happening(tree: &str, h: &Happening) {
    let when = if h.ts > 0 { format!(" at {}", clock(h.ts)) } else { String::new() };
    let corrected = h.corrects.map(|seq| format!(" (its words, written after its end #{seq} was told)")).unwrap_or_default();
    match h.what {
        Some(WaitFor::Turn) => println!("{} ended its turn{when}{corrected}, #{}:", h.handle, h.seq),
        Some(WaitFor::Asking) if h.refused.is_some() => println!("{} was refused a call by auto mode's check{when}, #{}:", h.handle, h.seq),
        Some(WaitFor::Asking) if h.kind == Some(olo_armada_proto::EventKind::DaemonNotice) => println!("{}{when}, #{}:", h.summary, h.seq),
        Some(WaitFor::Asking) => println!("{} asks{when}{}, #{}:", h.handle, if h.still_standing == Some(false) { " (answered since)" } else { "" }, h.seq),
        Some(WaitFor::Exit) => match (h.code, &h.became) {
            (Some(code), _) => println!("{} ended (exit code {code}){when}, #{}:", h.handle, h.seq),
            (None, Some(state)) => println!("{} can't go on: {}{when}, #{}:", h.handle, state.short_label(), h.seq),
            _ => println!("{}: {}{when}, #{}", h.handle, h.summary, h.seq),
        },
        _ => println!("{}: {}{when}", h.handle, h.summary),
    }
    if let Some(words) = &h.words {
        println!("{words}");
        if h.words_cut {
            println!("[its words were cut here: longer than this build keeps]");
        }
        if h.words_from.as_deref() == Some("screen") {
            println!("[read from its screen's last lines, not its harness's record: maybe not its whole answer]");
        }
    }
    if let Some(asked) = &h.approval {
        let tool = asked.tool.as_deref().unwrap_or("a tool");
        let from = match asked.words_from.as_str() {
            "hook" => "as its hook said",
            "hook_silent" => "read from its screen, its hook having said nothing",
            _ => "read from its screen",
        };
        println!("  {tool} ({from}): {}", asked.summary);
        if let Some(command) = &asked.command {
            for line in command.lines() {
                println!("    {line}");
            }
        }
        for choice in &asked.choices {
            let mode = if choice.changes_mode { " (changes its permission mode: --allow-mode-change)" } else { "" };
            println!("  {}. {}{mode}", choice.index, choice.label);
        }
        if h.still_standing != Some(false) {
            if asked.unread {
                // (A box taller than its terminal: `oa approve` of it is refused, `box_unread`.)
                println!("  not answered by `oa approve`: its box is taller than its terminal, so a person answers it there (tell them where, if they aren't looking)");
            } else {
                println!("  answer: oa approve {tree} {} {} CHOICE", h.handle, asked.approval_id);
            }
        }
    }
    if let Some(asked) = &h.question {
        println!("  {}", asked.prompt);
        for (i, option) in asked.options.iter().enumerate() {
            println!("  {}. {option}", i + 1);
        }
        if h.still_standing != Some(false) && asked.dialog.is_none() {
            println!("  answer: oa answer {tree} {} {} TEXT (or --file PATH)", h.handle, asked.question_id);
        }
    }
    if let Some(refused) = &h.refused {
        let reason = if refused.reason.is_empty() { String::new() } else { format!(" ({})", refused.reason) };
        println!("  {}{reason}:", refused.tool);
        for line in refused.call.lines() {
            println!("    {line}");
        }
        // (How many this turn, the latest, and what you can do about it: no box to answer.)
        println!("  {}", h.summary);
    }
    if let Some(state) = &h.became {
        let detail = match state {
            olo_armada_proto::AgentState::AuthExpired { detail, .. } | olo_armada_proto::AgentState::QuotaExhausted { detail, .. } | olo_armada_proto::AgentState::ContentFiltered { detail } => detail.clone(),
            _ => String::new(),
        };
        if !detail.is_empty() {
            println!("  {detail}");
        }
    }
    let kept = if h.kept_from_you > 0 { format!("; {} message(s) of yours kept for it, not yet given", h.kept_from_you) } else { String::new() };
    println!("  (now: {}{kept})", h.state_now);
}
