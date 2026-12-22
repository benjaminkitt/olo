//! `oa daemon scrollback [LINES] [--yes]`: how many lines of history every terminal on this
//! host keeps, said, or set by a person ([`Request::DaemonScrollback`]). Fewer lines than
//! the host keeps now removes the older lines of every terminal at once, for everyone who
//! uses it, so it is set only with `--yes`. An agent's request is refused by the daemon.

use std::path::Path;

use olo_armada_core::jobs::plain;
use olo_armada_proto::{DaemonStatus, Request, ResponseData, RpcEnvelope, RpcReply, SCROLLBACK_LINES_LEAST, SCROLLBACK_LINES_MOST};

const USAGE: &str = "usage: oa daemon scrollback [LINES] [--yes] [--json]";
const OLDER: &str = "This host’s Olo Agent Armada is older. Update it to change scrollback.";

/// `oa daemon scrollback`, run (`args` after `scrollback`): the exit code.
pub fn run(args: &[String], json: bool) -> i32 {
    match crate::server::client_socket_path() {
        Ok(sock) => run_at(&sock, args, json),
        Err(why) => {
            eprintln!("error: {why}");
            2
        }
    }
}

/// `n` with its thousands set apart ("25,000").
pub(crate) fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// [`run`] on the daemon at `sock`.
fn run_at(sock: &Path, args: &[String], json: bool) -> i32 {
    let mut lines = None;
    let mut yes = false;
    for a in args {
        match a.as_str() {
            "--yes" | "-y" => yes = true,
            word if lines.is_none() && !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) => lines = Some(word),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }
    let lines = match lines.map(str::parse::<u32>) {
        None => None,
        Some(Ok(n)) if (SCROLLBACK_LINES_LEAST..=SCROLLBACK_LINES_MOST).contains(&n) => Some(n),
        Some(_) => {
            eprintln!("Scrollback can be {} to {} lines.", thousands(SCROLLBACK_LINES_LEAST), thousands(SCROLLBACK_LINES_MOST));
            return 1;
        }
    };
    let caller = crate::cli::local_caller();
    let call = |request| crate::server::unix_rpc(sock, &RpcEnvelope { id: 1, caller: caller.clone(), request });
    // (The host's status first: one older than the setting can't read the request.)
    let host = match call(Request::DaemonStatus) {
        Ok(RpcReply { ok: true, data: Some(ResponseData::DaemonStatus(host)), .. }) => host,
        Ok(r) => return failed(&r, json),
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if host.scrollback_lines.is_none() {
        eprintln!("{OLDER}");
        return 1;
    }
    let Some(lines) = lines else {
        return said(&host, json);
    };
    match call(Request::DaemonScrollback { lines, lower: yes }) {
        Ok(RpcReply { ok: true, data: Some(ResponseData::DaemonStatus(host)), .. }) => {
            if json {
                return said(&host, json);
            }
            println!("Scrollback on this host is now {} lines.", thousands(host.scrollback_lines.unwrap_or(lines)));
            0
        }
        Ok(r) if r.error_code.as_deref() == Some("scrollback_lowers") && !json => {
            eprintln!("{} Add --yes to keep less.", one_line(r.error.as_deref().unwrap_or_default()));
            1
        }
        Ok(r) => failed(&r, json),
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// The host's scrollback said: "10,000 lines", or as JSON.
fn said(host: &DaemonStatus, json: bool) -> i32 {
    let lines = host.scrollback_lines.unwrap_or_default();
    if json {
        println!("{}", serde_json::json!({ "scrollback_lines": lines }));
    } else {
        println!("{} lines", thousands(lines));
    }
    0
}

fn failed(reply: &RpcReply, json: bool) -> i32 {
    if json {
        println!("{}", serde_json::to_string_pretty(reply).unwrap_or_default());
    } else {
        eprintln!("{}", one_line(reply.error.as_deref().unwrap_or("unknown error")));
    }
    1
}

/// The daemon's words as one line a terminal shows as they are.
fn one_line(text: &str) -> String {
    plain(text).replace(['\n', '\t'], " ")
}
