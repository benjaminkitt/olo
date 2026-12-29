//! A host's `olo forward` (`rex do olo.forward`): a server the host
//! reaches, reached from this computer at a port the agent names (HACKING,
//! Rex, "Forwards a host makes"). What it asks, read here from its own
//! arguments, and the words of its answers; the hub makes and closes the
//! forwards (`RexHubInner::bridge_forward`). The forward listens on this
//! computer's 127.0.0.1 alone, at the target's own port unless told
//! otherwise: a sign-in link, a cookie and the address a service sends the
//! browser back to name one port, so it must be the same here as there.

use serde::{Deserialize, Serialize};
use serde_json::json;

/// A forward's block this Rex made on a host's server, as it is written
/// down (`made.json` in Rex's state folder) until the server has it no
/// more: so that one this Rex lost (it ended without closing it, a crash,
/// not an upgrade, which takes its own up again) is closed as the host
/// next connects, and no other's is (another desktop's Rex, away, comes
/// back for its own: they can't all be closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeBlock {
    pub host_key: String,
    pub session_id: String,
    pub block_id: String,
    /// The client of this Rex's that made it (its id on that server): after
    /// a crash the server may list it as that client's still, away, not
    /// as no one's.
    #[serde(default)]
    pub owner: Option<String>,
}

/// Where the forwards' blocks this Rex made are written.
fn made_path() -> std::path::PathBuf {
    crate::alternate::profile().map_or_else(|| olo_xdg::state_dir().join("rex"), std::path::Path::to_owned).join("forwards-made.json")
}

/// (One at a time: two forwards made at once each write the list.)
static MADE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The forwards' blocks this Rex made, as written.
pub fn made_blocks() -> Vec<MadeBlock> {
    let _one = MADE.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::read(made_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// The list changed by `change`, written again (atomically).
pub fn change_made(change: impl FnOnce(&mut Vec<MadeBlock>)) {
    let _one = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let path = made_path();
    let mut made: Vec<MadeBlock> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    change(&mut made);
    let Ok(bytes) = serde_json::to_vec_pretty(&made) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let new = path.with_extension("json.new");
    if std::fs::write(&new, bytes).is_ok() {
        let _ = std::fs::rename(&new, &path);
    }
}

/// Of the blocks this Rex made on `host_key`'s server (`made`), as the
/// host connects: which to close, lost by this Rex (none is a forward
/// running here, `here`, or being taken up again after an upgrade,
/// `resuming`; the server lists it as no one's, or as the client of this
/// Rex's that made it, not `me`, today's: gone, or away after a crash),
/// and which to forget (the server has it no more). Another client's is
/// left (another desktop's Rex comes back for its own). `listed`: the
/// session's blocks the server has, by id, with their owners; a session
/// not asked (`None`) leaves its blocks as they are.
pub fn lost_and_gone<'a>(
    made: &'a [MadeBlock],
    host_key: &str,
    me: Option<&str>,
    here: &[String],
    resuming: &[String],
    listed: &dyn Fn(&str) -> Option<std::collections::HashMap<String, Option<String>>>,
) -> (Vec<&'a MadeBlock>, Vec<&'a MadeBlock>) {
    let (mut lost, mut gone) = (Vec::new(), Vec::new());
    for m in made.iter().filter(|m| m.host_key == host_key && !here.contains(&m.block_id) && !resuming.contains(&m.block_id)) {
        let Some(blocks) = listed(&m.session_id) else { continue };
        match blocks.get(&m.block_id) {
            None => gone.push(m),
            Some(None) => lost.push(m),
            Some(Some(owner)) if m.owner.as_deref() == Some(owner.as_str()) && me != Some(owner.as_str()) => lost.push(m),
            Some(Some(_)) => {}
        }
    }
    (lost, gone)
}

/// What the command says of itself (`olo forward --help`), and after a
/// mistake.
pub const USAGE: &str = "\
usage: olo forward TARGET [--port N | --any-port] [--keep]
       olo forward ls [--json]
       olo forward close PORT… | --all

olo forward TARGET   reach TARGET, a server this host reaches, from the
                     Olo desktop: its browser and its Agent Screens open it
                     at localhost:PORT there. TARGET is a port of this host
                     (5173), HOST:PORT, or a URL (http://localhost:5173/app).
                     PORT there is TARGET's own, so sign-in links, cookies
                     and callbacks name the same address there as here;
                     --port N chooses another, --any-port a free one.
                     --keep saves the forward so Rex brings it back when Rex
                     starts and when the host reconnects, even if this Rex
                     session ends; otherwise it lasts until closed or this
                     Rex session ends (over Rex's upgrades too).
olo forward ls       this host's forwards on the Olo desktop: the port
                     there, what it reaches, how it stands, who made it.
olo forward close    closes forwards made from this host, by their port on
                     the desktop (--all: every one, including kept ones);
                     the person's own are theirs to close, in Rex.
";

/// Who made a forward: the person (the Ports list's Forward), a page a
/// host's address opened (`olo open http://localhost:…`, a link clicked in
/// a pane), or a host's `olo forward`. A host closes only what was made
/// from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Made {
    #[default]
    Person,
    Link,
    Agent,
}

impl Made {
    /// As `olo forward ls` says it.
    pub fn said(self) -> &'static str {
        match self {
            Made::Person => "the person",
            Made::Link => "a page opened",
            Made::Agent => "olo forward",
        }
    }
    /// Short title-case label for the Ports list's `Made by` column (the
    /// app's pane in Preferences).
    pub fn short(self) -> &'static str {
        match self {
            Made::Person => "You",
            Made::Link => "Link",
            Made::Agent => "Agent",
        }
    }
    /// Whether a host's `olo forward close` may close it.
    pub fn hosts(self) -> bool {
        self != Made::Person
    }
}

/// What a host's `olo forward` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// A forward to `host:port` as the host reaches it, at `here` on this
    /// computer: `Some(0)` a free port, `None` the target's own (or a free
    /// one for a port under 1024). `url`: the target as a URL, given so,
    /// for the answer: the same URL at its port here. `keep`: persisted in
    /// desktop settings and recreated on Rex restart / host reconnect.
    Make {
        host: String,
        port: u16,
        here: Option<u16>,
        url: Option<String>,
        keep: bool,
    },
    List {
        json: bool,
    },
    Close {
        ports: Vec<u16>,
        all: bool,
    },
    Help,
}

/// The lowest port a host's forward listens on here: below it are the
/// system's.
pub const LOWEST: u16 = 1024;

fn port_of(text: &str) -> Result<u16, String> {
    text.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("{text} isn't a port (1 to 65535)"))
}

/// `olo forward`'s arguments, read.
pub fn ask(args: &[String]) -> Result<Ask, String> {
    let mut it = args.iter().map(String::as_str);
    let Some(first) = it.next() else { return Err("say what to forward".into()) };
    let rest: Vec<&str> = it.collect();
    match first {
        "-h" | "--help" | "help" => Ok(Ask::Help),
        "ls" | "list" | "--list" => match rest.as_slice() {
            [] => Ok(Ask::List { json: false }),
            ["--json"] => Ok(Ask::List { json: true }),
            _ => Err(format!("olo forward {first} takes only --json")),
        },
        "close" | "stop" | "--close" | "--stop" => {
            if rest == ["--all"] {
                return Ok(Ask::Close { ports: Vec::new(), all: true });
            }
            if rest.is_empty() {
                return Err("say which forwards to close: their ports on the Olo desktop, or --all".into());
            }
            Ok(Ask::Close { ports: rest.iter().map(|p| port_of(p)).collect::<Result<_, _>>()?, all: false })
        }
        target => {
            if target.starts_with('-') {
                return Err("say what to forward first: olo forward TARGET [--port N | --any-port] [--keep]".into());
            }
            let (host, port, url) = target_of(target)?;
            let mut here = None;
            let mut keep = false;
            let mut rest = rest.into_iter();
            while let Some(flag) = rest.next() {
                match flag {
                    "--keep" => keep = true,
                    "--any-port" => here = Some(0),
                    "--port" | "-p" => here = Some(port_of(rest.next().ok_or("--port takes a port")?)?),
                    other => match other.strip_prefix("--port=") {
                        Some(p) => here = Some(port_of(p)?),
                        None => return Err(format!("{other} isn't one of olo forward's options")),
                    },
                }
            }
            if let Some(p) = here.filter(|p| *p != 0 && *p < LOWEST) {
                return Err(format!("port {p} is the system's on the Olo desktop: choose one of {LOWEST} or above, or --any-port"));
            }
            Ok(Ask::Make { host, port, here, url, keep })
        }
    }
}

/// A target as `rex forward open` reads one: a port of the host's own,
/// `host:port`, or a URL (its port the scheme's where it has none).
fn target_of(target: &str) -> Result<(String, u16, Option<String>), String> {
    if target.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(("localhost".into(), port_of(target)?, None));
    }
    let (scheme, rest) = match target.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, target),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']').ok_or_else(|| format!("{target} has an address without its ]"))?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(format!("{target} names no host"));
    }
    let port = match (port, scheme.as_deref()) {
        (Some(p), _) => port_of(p)?,
        (None, Some("http" | "ws")) => 80,
        (None, Some("https" | "wss")) => 443,
        (None, _) => return Err(format!("{target} names no port")),
    };
    let host = if host == "0.0.0.0" { "localhost" } else { host };
    Ok((host.to_owned(), port, scheme.map(|_| target.to_owned())))
}

/// Where a forward's target is reached on this computer: the URL given,
/// at its port here (a loopback host kept as it was written: `localhost`
/// stays `localhost`, as a cookie names it; another becomes `localhost`),
/// or `localhost:PORT`.
pub fn address_here(url: Option<&str>, here: u16) -> String {
    let Some(url) = url else { return format!("localhost:{here}") };
    let Some((scheme, rest)) = url.split_once("://") else { return format!("localhost:{here}") };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let named = authority.strip_prefix('[').and_then(|a| a.split_once(']')).map_or_else(|| authority.rsplit_once(':').map_or(authority, |(h, _)| h), |(h, _)| h);
    let shown = if named == "localhost" || named == "127.0.0.1" { named } else { "localhost" };
    format!("{scheme}://{shown}:{here}{path}")
}

/// A forward as `olo forward ls` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its port on this computer (`0` when waiting for a free port).
    pub port: u16,
    /// What it reaches, as the host does (`localhost:5173`).
    pub to: String,
    /// How it stands: forwarded, waiting (its host away), failed (why).
    pub state: String,
    pub made: Made,
    /// Kept across Rex restarts and host reconnects (`--keep`).
    pub kept: bool,
}

/// `olo forward ls`'s answer: a table, or JSON.
pub fn listed(rows: &[Listed], as_json: bool) -> String {
    if as_json {
        let rows: Vec<_> = rows.iter().map(|r| json!({ "port": r.port, "to": r.to, "state": r.state, "made_by": r.made.said(), "kept": r.kept })).collect();
        return format!("{}\n", serde_json::Value::Array(rows));
    }
    if rows.is_empty() {
        return String::new();
    }
    let port_str = |r: &Listed| if r.port == 0 { "–".to_owned() } else { r.port.to_string() };
    let made_str = |r: &Listed| if r.kept { format!("{} (kept)", r.made.said()) } else { r.made.said().to_owned() };
    let width = |f: &dyn Fn(&Listed) -> usize, head: &str| rows.iter().map(f).max().unwrap_or(0).max(head.len());
    let (wp, wt, ws) = (width(&|r| port_str(r).len(), "PORT"), width(&|r| r.to.len(), "TO"), width(&|r| r.state.len(), "STATE"));
    let mut out = format!("{:wp$}  {:wt$}  {:ws$}  MADE BY\n", "PORT", "TO", "STATE");
    for r in rows {
        out.push_str(&format!("{:<wp$}  {:wt$}  {:ws$}  {}\n", port_str(r), r.to, r.state, made_str(r)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(line: &str) -> Result<Ask, String> {
        ask(&line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    fn make(host: &str, port: u16, here: Option<u16>, url: Option<&str>) -> Ask {
        Ask::Make { host: host.into(), port, here, url: url.map(str::to_owned), keep: false }
    }

    /// As `rex forward open` reads a target: a port is the host's own, a
    /// URL says its host and port (the scheme's where it names none), and
    /// the port here is the target's unless chosen.
    #[test]
    fn a_target_reads_as_rex_forward_open_reads_one() {
        assert_eq!(asked("5173"), Ok(make("localhost", 5173, None, None)));
        assert_eq!(asked("5173 --keep"), Ok(Ask::Make { host: "localhost".into(), port: 5173, here: None, url: None, keep: true }));
        assert_eq!(asked("5173 --port 8080 --keep"), Ok(Ask::Make { host: "localhost".into(), port: 5173, here: Some(8080), url: None, keep: true }));
        assert_eq!(asked("5173 --keep --any-port"), Ok(Ask::Make { host: "localhost".into(), port: 5173, here: Some(0), url: None, keep: true }));
        assert_eq!(asked("5173 --port 8080"), Ok(make("localhost", 5173, Some(8080), None)));
        assert_eq!(asked("5173 --port=8080"), Ok(make("localhost", 5173, Some(8080), None)));
        assert_eq!(asked("5173 --any-port"), Ok(make("localhost", 5173, Some(0), None)));
        assert_eq!(asked("db.internal:5432"), Ok(make("db.internal", 5432, None, None)));
        assert_eq!(asked("[::1]:9000"), Ok(make("::1", 9000, None, None)));
        assert_eq!(asked("0.0.0.0:3000"), Ok(make("localhost", 3000, None, None)));
        let url = "http://localhost:5173/sign-in?next=/a";
        assert_eq!(asked(url), Ok(make("localhost", 5173, None, Some(url))));
        assert_eq!(asked("https://app.test/x"), Ok(make("app.test", 443, None, Some("https://app.test/x"))));
        assert_eq!(asked("http://user@127.0.0.1:8000"), Ok(make("127.0.0.1", 8000, None, Some("http://user@127.0.0.1:8000"))));
        assert_eq!(asked("ls"), Ok(Ask::List { json: false }));
        assert_eq!(asked("list --json"), Ok(Ask::List { json: true }));
        assert_eq!(asked("close 5173 8080"), Ok(Ask::Close { ports: vec![5173, 8080], all: false }));
        assert_eq!(asked("close --all"), Ok(Ask::Close { ports: vec![], all: true }));
        assert_eq!(asked("--help"), Ok(Ask::Help));
    }

    /// What isn't a forward is said, never guessed at: a port of the
    /// system's here, a target without a port, a flag it doesn't know.
    #[test]
    fn what_isnt_a_forward_is_said() {
        for (line, says) in [
            ("", "say what"),
            ("5173 --port 80", "system's"),
            ("5173 --port 0", "isn't a port"),
            ("70000", "isn't a port"),
            ("db.internal", "names no port"),
            ("5173 --bind 0.0.0.0", "--bind isn't"),
            ("--port 5173", "say what to forward first"),
            ("close", "say which"),
            ("close five", "five isn't a port"),
            ("ls -a", "only --json"),
        ] {
            let why = asked(line).expect_err(line);
            assert!(why.contains(says), "{line}: {why}");
        }
    }

    /// The answer is where to go here: the URL given, at its port here,
    /// `localhost` kept as written (a cookie for localhost isn't one for
    /// 127.0.0.1), any other host made this computer's.
    #[test]
    fn the_address_here_keeps_what_a_page_names() {
        assert_eq!(address_here(None, 5173), "localhost:5173");
        assert_eq!(address_here(Some("http://localhost:5173/sign-in?x=1"), 5173), "http://localhost:5173/sign-in?x=1");
        assert_eq!(address_here(Some("http://localhost:5173"), 40001), "http://localhost:40001");
        assert_eq!(address_here(Some("http://127.0.0.1:8000/a"), 8000), "http://127.0.0.1:8000/a");
        assert_eq!(address_here(Some("https://app.test/x"), 40002), "https://localhost:40002/x");
        assert_eq!(address_here(Some("http://[::1]:9000/"), 9000), "http://localhost:9000/");
    }

    #[test]
    fn a_forward_this_rex_lost_is_closed_and_no_other() {
        let m = |host: &str, session: &str, block: &str| MadeBlock { host_key: host.into(), session_id: session.into(), block_id: block.into(), owner: Some("client:old".into()) };
        let made = vec![
            m("far", "s1", "lost"),
            m("far", "s1", "away"),
            m("far", "s1", "mine-now"),
            m("far", "s1", "running"),
            m("far", "s1", "resuming"),
            m("far", "s1", "gone"),
            m("far", "s1", "taken"),
            m("far", "s2", "unasked"),
            m("other", "s1", "elsewhere"),
        ];
        let listed = |session: &str| -> Option<std::collections::HashMap<String, Option<String>>> {
            (session == "s1").then(|| {
                [("lost", None), ("away", Some("client:old")), ("mine-now", Some("client:new")), ("running", None), ("resuming", None), ("taken", Some("client:another"))]
                    .into_iter()
                    .map(|(b, o)| (b.to_owned(), o.map(str::to_owned)))
                    .collect()
            })
        };
        let (lost, gone) = lost_and_gone(&made, "far", Some("client:new"), &["running".into()], &["resuming".into()], &listed);
        let ids = |v: Vec<&MadeBlock>| v.into_iter().map(|m| m.block_id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(lost), ["lost", "away"], "no one's, or the old client's of this Rex; not running here, not being taken up again");
        assert_eq!(ids(gone), ["gone"], "the server has it no more");
    }

    #[test]
    fn the_list_is_a_table_or_json() {
        let rows = [
            Listed { port: 5173, to: "localhost:5173".into(), state: "forwarded".into(), made: Made::Agent, kept: false },
            Listed { port: 40001, to: "db.internal:5432".into(), state: "waiting".into(), made: Made::Person, kept: true },
        ];
        assert_eq!(listed(&rows, false), "PORT   TO                STATE      MADE BY\n5173   localhost:5173    forwarded  olo forward\n40001  db.internal:5432  waiting    the person (kept)\n");
        let parsed: serde_json::Value = serde_json::from_str(&listed(&rows, true)).unwrap();
        assert_eq!(parsed[0]["kept"], false);
        assert_eq!(parsed[1]["made_by"], "the person");
        assert_eq!(parsed[1]["kept"], true);
        assert_eq!(listed(&[], false), "");
        assert_eq!(listed(&[], true), "[]\n");
    }
}
