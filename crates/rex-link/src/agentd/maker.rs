//! Who made a tab: the `rex` command that asked the server for it.
//!
//! An agent that wants a shell, a build's log or another agent beside it
//! doesn't always ask `olo agent start` for it: it runs `rex run` or
//! `rex window new`, and the server makes a tab that belongs to nobody
//! (Rex has no tab under a tab). In Olo Rex Client that tab stood at
//! the top level, beside the agent that made it (Ben, 2026-12-02: "it
//! forgets to put it under itself … figure out a way to always reliably
//! know without the agent having to tell us").
//!
//! The server says who asked, once, as it happens: each `rex` command
//! is a client of its own, and the session is told `client_connected`
//! with that client's process (`principal.pid`), then
//! `block_owner_changed` (`reason: "create"`, `owner`: that client) for
//! the pane it makes, then `window_created`. The pane itself keeps
//! nothing of its maker (its program is the server's child, with the
//! server's environment), and the command is gone a few milliseconds
//! later: so its family and what its environment names are read here
//! the instant its connection is told ([`Maker::read`], from
//! `rex::run`, before anything else is done with the event). Measured
//! on this computer, 2026-12-02: 600 of 600 makers read (200 of them
//! with every core four times oversubscribed), the maker alive 2.6 ms at
//! least after a read that takes 0.18 ms. One that is missed leaves its
//! tab at the top level, as before: nothing is guessed.
//!
//! Whose the tab is, from that ([`Service::parent_of_maker`] in
//! `service.rs`): the child of this service whose program is among the
//! maker's family; else the pane the maker's `REX_BLOCK` names, where
//! that pane's own program is among its family (a `REX_BLOCK` kept by a
//! server that runs many windows' commands, Codex's, names a pane the
//! maker doesn't run in) and an agent is of it too, between the maker
//! and that program, or the pane's tab is itself a child's or a tab
//! placed so (a person who types `rex run` at a shell's prompt gets a
//! tab of their own); else the Codex child whose conversation the
//! maker's `CODEX_THREAD_ID` names.

/// A process of a maker's family: its number, and when it began (clock
/// ticks since boot, the 22nd field of `/proc/PID/stat`), by which a
/// number given to another process since is told from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kin {
    pub pid: i32,
    pub began: u64,
}

/// Who made a tab, as read while it was there to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Maker {
    /// The maker and its family above it, itself first, up to the first
    /// process (which is nobody's family).
    pub chain: Vec<Kin>,
    /// The pane its environment names (`REX_BLOCK`), as it names it.
    pub block: Option<String>,
    /// Codex's conversation its environment names (`CODEX_THREAD_ID`):
    /// a command a Codex ran.
    pub codex_thread: Option<String>,
}

/// `/proc/PID/stat`'s parent and beginning (its 4th and 22nd fields;
/// the 2nd, the program's name in brackets, may hold anything).
fn stat_of(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut rest = stat[stat.rfind(')')? + 1..].split_ascii_whitespace();
    let ppid = rest.nth(1)?.parse().ok()?;
    let began = rest.nth(17)?.parse().ok()?;
    Some((ppid, began))
}

impl Maker {
    /// Process `pid`, read now: its parent first (the one link that goes
    /// with it), then what its environment names, then its family above,
    /// which outlives it. None where it has gone already.
    pub fn read(pid: i32) -> Option<Maker> {
        let (mut parent, began) = stat_of(pid)?;
        let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let named = |key: &str| env.split(|&b| b == 0).find_map(|var| var.strip_prefix(key.as_bytes())).map(|v| String::from_utf8_lossy(v).trim().to_owned()).filter(|v| !v.is_empty());
        let (block, codex_thread) = (named("REX_BLOCK="), named("CODEX_THREAD_ID="));
        let mut chain = vec![Kin { pid, began }];
        while parent > 1 && chain.len() < 64 && !chain.iter().any(|k| k.pid == parent) {
            let Some((above, began)) = stat_of(parent) else { break };
            chain.push(Kin { pid: parent, began });
            parent = above;
        }
        Some(Maker { chain, block, codex_thread })
    }

    /// Whether process `pid` is of its family (itself too).
    pub fn has(&self, pid: i32) -> bool {
        self.chain.iter().any(|k| k.pid == pid)
    }

    /// Whether a coding agent is of its family from itself up to process
    /// `top` (a pane's own program: what is above that is the server's
    /// family, and whoever started the server is no pane's agent): one
    /// that runs still as the process it was then, and whose program is
    /// an agent's (`olo_agent_screen::identify`). Reads `/proc`: call it
    /// off the async threads.
    pub fn agent_within(&self, top: i32) -> bool {
        let Some(last) = self.chain.iter().position(|kin| kin.pid == top) else { return false };
        self.chain[..=last].iter().any(|kin| {
            if stat_of(kin.pid).is_none_or(|(_, began)| began != kin.began) {
                return false;
            }
            let dir = std::path::PathBuf::from(format!("/proc/{}", kin.pid));
            let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            let exe = std::fs::read_link(dir.join("exe")).map(|p| p.display().to_string()).unwrap_or_default();
            let args: Vec<String> =
                std::fs::read(dir.join("cmdline")).map(|b| b.split(|&c| c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect()).unwrap_or_default();
            olo_agent_screen::identify(comm.trim(), &exe, &args).is_some()
        })
    }
}

/// The process a session's `client_connected` names, where it is one of
/// this host's own (`principal.kind` is `peer`: it came by the server's
/// socket, and has a number here) and not this one: `(client_id, pid)`.
pub fn connected(payload: &serde_json::Value) -> Option<(&str, i32)> {
    let principal = &payload["principal"];
    if principal["kind"].as_str() != Some("peer") {
        return None;
    }
    let pid = i32::try_from(principal["pid"].as_i64()?).ok().filter(|pid| *pid > 1 && *pid as u32 != std::process::id())?;
    Some((payload["client_id"].as_str().filter(|id| !id.is_empty())?, pid))
}

/// A plain shell or a script named `claude` runs a command for the test.
/// Both processes end when the fixture drops.
#[cfg(test)]
pub(super) struct Ran {
    pub shell: std::process::Child,
    pub command: i32,
    _scratch: Option<tempfile::TempDir>,
}

#[cfg(test)]
impl Ran {
    pub fn new(agent: bool, env: &[(&str, &str)]) -> Ran {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::fd::OwnedFd;
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixStream;
        use std::process::Stdio;
        // The shell reaps its own command when this fixture closes stdin.
        // No signal goes to a process number read from the shell's output.
        let script = "exec 3<&0; /bin/cat <&3 & echo $!; wait";
        let (mut run, scratch) = if agent {
            let (scratch, dir) = crate::scratch::new("maker");
            let program = dir.join("claude");
            std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            (std::process::Command::new(program), Some(scratch))
        } else {
            let mut sh = std::process::Command::new("/bin/sh");
            sh.args(["-c", script]);
            (sh, None)
        };
        let (read, write) = UnixStream::pair().unwrap();
        read.set_read_timeout(Some(std::time::Duration::from_secs(75))).unwrap();
        run.env_clear().envs(env.iter().copied()).stdin(Stdio::piped()).stdout(Stdio::from(OwnedFd::from(write)));
        let mut ran = Ran { shell: run.spawn().expect("the shell"), command: 0, _scratch: scratch };
        drop(run);
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        ran.command = line.trim().parse().expect("the command's pid");
        // The shell can report $! during exec, when /proc/PID/environ
        // reads empty. Only the new program can echo this line.
        writeln!(ran.shell.stdin.as_mut().unwrap(), "ready").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        ran
    }

    /// Who its command is ([`Maker::read`]).
    pub fn maker(&self) -> Maker {
        Maker::read(self.command).expect("read while it runs")
    }
}

#[cfg(test)]
impl Drop for Ran {
    fn drop(&mut self) {
        drop(self.shell.stdin.take());
        let _ = self.shell.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that runs is read as its maker would be: its family is
    /// itself, then the shell that ran it, then this test, and what its
    /// environment names is its own (not this test's); one that has gone
    /// is nobody. And whether a coding agent is of its family is told by
    /// the programs from it up to its pane's own (here the shell that ran
    /// it; whoever runs this test, an agent as often as a person, is
    /// above that and is nobody's agent here): a script named as an
    /// agent's is one, a plain shell isn't (a person's own `rex run`
    /// makes a tab of their own). What the placing of a tab rests on, on
    /// real processes.
    #[test]
    fn a_running_command_is_read_with_its_family_and_what_its_environment_names() {
        let ran = Ran::new(false, &[("REX_BLOCK", "block:made-from"), ("CODEX_THREAD_ID", "thread-7")]);
        let maker = ran.maker();
        assert_eq!(maker.chain[0].pid, ran.command);
        assert_eq!(maker.chain[1].pid, ran.shell.id() as i32, "the shell that ran it");
        assert!(maker.has(std::process::id() as i32), "and this test above it: {:?}", maker.chain);
        assert_eq!((maker.block.as_deref(), maker.codex_thread.as_deref()), (Some("block:made-from"), Some("thread-7")));
        assert!(!maker.agent_within(ran.shell.id() as i32), "a plain shell ran it");
        let shell = ran.shell.id() as i32;
        drop(ran);
        // (Gone, and waited for: nobody.)
        assert_eq!(Maker::read(shell), None);

        let by_agent = Ran::new(true, &[]);
        let maker = by_agent.maker();
        assert_eq!((maker.block.as_deref(), maker.codex_thread.as_deref()), (None, None));
        assert!(maker.agent_within(by_agent.shell.id() as i32), "a program named as an agent's ran it");
        assert!(!maker.agent_within(1), "nor up to a process that is none of its family");
    }

    /// Only a client of this host's own socket has a process to read: a
    /// desktop's connection (another kind of principal) and one with no
    /// number are nobody's.
    #[test]
    fn only_a_peer_of_the_servers_socket_is_read() {
        let peer = serde_json::json!({ "client_id": "client:1", "principal": { "kind": "peer", "pid": 4242, "uid": 1000 } });
        assert_eq!(connected(&peer), Some(("client:1", 4242)));
        assert_eq!(connected(&serde_json::json!({ "client_id": "client:2", "principal": { "kind": "token", "name": "desktop" } })), None);
        assert_eq!(connected(&serde_json::json!({ "client_id": "client:3", "principal": { "kind": "peer" } })), None);
        let me = serde_json::json!({ "client_id": "client:4", "principal": { "kind": "peer", "pid": std::process::id() } });
        assert_eq!(connected(&me), None, "this service's own connection");
    }
}
