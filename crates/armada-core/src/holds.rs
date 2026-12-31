//! The daemon's side of two roads a connection may turn into, after its first line: a hold
//! (`oa slot exec`, `oa lock exec`: [`olo_armada_proto::holds`]) and a job's log, read or
//! followed (`oa job log`: [`olo_armada_proto::job_log`]).

use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use olo_armada_proto::holds::{HoldAsk, HoldSaid};
use olo_armada_proto::job_log::{JobLogAsk, JobLogPosition, JobLogSaid, TAIL_MAX_BYTES};
use olo_armada_proto::{CallerContext, Principal};

use crate::engine::access::Who;
use crate::engine::ArmadaEngine;

/// Serves a connection turned to a hold (`said`: its ask, after the header): `principal`'s,
/// as the socket it came in on says, and its process's, as the kernel says it.
pub fn serve_hold(engine: &ArmadaEngine, said: &str, conn: UnixStream, principal: &Principal) {
    let cred = crate::endpoints::peer_cred(&conn);
    let Ok(mut out) = conn.try_clone() else { return };
    let mut say = |answer: HoldSaid| serde_json::to_string(&answer).is_ok_and(|json| out.write_all(format!("{json}\n").as_bytes()).is_ok());
    let ask = match serde_json::from_str::<HoldAsk>(said) {
        Ok(ask) => ask,
        Err(e) => {
            say(HoldSaid::Refused { why: format!("not a hold's ask: {e}") });
            return;
        }
    };
    let Some((pid, uid)) = cred else {
        say(HoldSaid::Refused { why: "the process asking isn't known".into() });
        return;
    };
    // (A pin's source's run takes no slot and holds no lock: `pin_source`.)
    if let Some(pin) = engine.pin_source_of(pid) {
        say(HoldSaid::Refused { why: crate::engine::pin_source_refusal(&pin) });
        return;
    }
    // (Its pid and user the kernel's, as the listener sets them for every request.)
    let caller = CallerContext { principal: principal.clone(), peer_pid: Some(pid), peer_uid: Some(uid), verified_from_socket: true, ..Default::default() };
    // (An agent's holder named with its tree, `TREE/HANDLE:PID`: the host's slots and locks
    // are every tree's, and a person sees whose each holder is. An agent is told those of its
    // own tree by their handles, as `oa slot list` tells it.)
    let (tree, who) = match engine.who(&caller) {
        Ok(Who::Agent(agent)) if engine.db.account_blocked(&agent) => {
            say(HoldSaid::Refused { why: "Account Pool has paused new commands for this agent.".into() });
            return;
        }
        Ok(Who::Agent(agent)) => (Some(agent.manifest.tree_id.clone()), format!("{}/{}", agent.manifest.tree_id, agent.manifest.handle)),
        Ok(Who::Person) => (None, format!("@{}", std::env::var("USER").unwrap_or_else(|_| "person".into()))),
        Err((_, why)) => {
            say(HoldSaid::Refused { why });
            return;
        }
    };
    let holder = format!("{who}:{pid}");
    let own = tree.as_deref().map(|t| format!("{t}/"));
    let short = |h: String| match &own {
        Some(own) => h.strip_prefix(own.as_str()).map(str::to_owned).unwrap_or(h),
        None => h,
    };
    let mut told = |answer: HoldSaid| {
        say(match answer {
            HoldSaid::Waiting { ahead, held_by } => HoldSaid::Waiting { ahead, held_by: held_by.into_iter().map(short).collect() },
            HoldSaid::Held { holder, kept } => HoldSaid::Held { holder: short(holder), kept },
            other => other,
        })
    };
    engine.jobs.hold(&ask, tree.as_deref(), &holder, &conn, &mut told);
}

/// Serves a connection turned to a job's log (`said`: its ask, after the header): its first
/// line, then its bytes, followed as they are written where asked, until the job has ended.
pub fn serve_log(engine: &ArmadaEngine, said: &str, mut out: UnixStream, principal: &Principal) {
    let refuse = |out: &mut UnixStream, why: String| {
        if let Ok(json) = serde_json::to_string(&JobLogSaid { job: None, refused: Some(why), from: 0, end: None }) {
            let _ = out.write_all(format!("{json}\n").as_bytes());
        }
    };
    let ask = match serde_json::from_str::<JobLogAsk>(said) {
        Ok(ask) => ask,
        Err(e) => return refuse(&mut out, format!("not a job log's ask: {e}")),
    };
    // (Its pid and user the kernel's, as the listener sets them for every request.)
    let cred = crate::endpoints::peer_cred(&out);
    let caller = CallerContext { principal: principal.clone(), peer_pid: cred.map(|c| c.0), peer_uid: cred.map(|c| c.1), verified_from_socket: cred.is_some(), ..Default::default() };
    let who = match engine.who(&caller) {
        Ok(who) => who,
        Err((_, why)) => return refuse(&mut out, why),
    };
    let job = engine.db.get_job(&ask.job_id).ok().flatten().filter(|job| match &who {
        Who::Agent(agent) => agent.manifest.tree_id == job.tree_id,
        Who::Person => true,
    });
    let Some(job) = job else { return refuse(&mut out, format!("no job `{}`", ask.job_id)) };
    if !engine.may_read_job(&who, &job) {
        return refuse(&mut out, format!("the log of job `{}` is for the agent that asked for it, those above that agent, and its tree’s lead", job.name));
    }
    // Open only this job's file, after the reader check. A resume must
    // still refer to that same open file and fit inside it.
    let log_path = crate::jobs::log_file_of(&job).map(Path::to_owned).unwrap_or_default();
    let path = log_path.as_path();
    let open = || engine.jobs.read_log(&job);
    let changed = || format!("the log for job `{}` changed or disappeared", ask.job_id);
    let Ok(mut first) = open() else { return refuse(&mut out, changed()) };
    let position = first.as_ref().and_then(|file| {
        use std::os::unix::fs::MetadataExt as _;
        let meta = file.metadata().ok()?;
        Some(JobLogPosition { device: meta.dev(), inode: meta.ino(), offset: meta.len() })
    });
    if first.is_some() && position.is_none() {
        return refuse(&mut out, changed());
    }
    let end = position.filter(|_| ask.follow);
    let length = position.map_or(0, |p| p.offset);
    let from = match ask.resume {
        Some(at) if end.is_some_and(|e| e.device == at.device && e.inode == at.inode && at.offset <= e.offset) => at.offset,
        Some(_) => return refuse(&mut out, format!("the log for job `{0}` changed or disappeared. Check it with `oa job log {0}`.", ask.job_id)),
        None => match (&first, ask.tail_lines) {
            (Some(log), Some(lines)) => match tail_start(log, length, lines) {
                Ok(from) => from,
                Err(_) => return refuse(&mut out, changed()),
            },
            _ => 0,
        },
    };
    let ended = if ask.follow { engine.jobs.on_end(&job.job_id) } else { None };
    // A queued job can create its log and end between open and on_end.
    // If it had no log when asked, all its bytes are new, even for --tail 0.
    if ask.follow && ended.is_none() && first.is_none() {
        first = match open() {
            Ok(file) => file,
            Err(_) => return refuse(&mut out, changed()),
        };
    }
    let mut first = first.map(|log| (log, from));
    let Ok(json) = serde_json::to_string(&JobLogSaid { job: Some(job.clone()), refused: None, from, end }) else { return };
    if out.write_all(format!("{json}\n").as_bytes()).is_err() {
        return;
    }
    let Some(ended) = ended else {
        if let Some((log, mut at)) = first {
            let _ = send_from(&log, &mut at, &mut out, (!ask.follow).then_some(length));
        }
        return;
    };
    // (Written to: told by inotify. Ended: its pipe's other end dropped. The client gone: its
    // connection's close. Nothing else wakes it. A job waiting its turn has no log yet, which
    // its runner makes as it starts: its folder is watched till then, before it is looked for,
    // so a log made after the look is told.)
    // SAFETY: a new inotify instance of ours.
    let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if raw < 0 {
        return;
    }
    // SAFETY: just made, ours alone.
    let watch = unsafe { OwnedFd::from_raw_fd(raw) };
    let add_watch = |at: &Path, mask: u32| {
        let c_path = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).ok()?;
        // SAFETY: a watch on our instance, of a NUL-ended path.
        let wd = unsafe { libc::inotify_add_watch(watch.as_raw_fd(), c_path.as_ptr(), mask) };
        (wd >= 0).then_some(wd)
    };
    let (mut log, mut folder) = (None, None);
    loop {
        if log.is_none() {
            if folder.is_none() {
                let Some(wd) = path.parent().and_then(|at| add_watch(at, libc::IN_CREATE | libc::IN_MODIFY | libc::IN_CLOSE_WRITE)) else { return };
                folder = Some(wd);
            }
            if let Some(found) = first.take().or_else(|| open().ok().flatten().map(|log| (log, 0))) {
                // (Its own watch made before it is read: a write after the read is told. The
                // folder's other files wake it no more.)
                if add_watch(&crate::jobs::descriptor(&found.0), libc::IN_MODIFY | libc::IN_CLOSE_WRITE).is_none() {
                    return;
                }
                if let Some(wd) = folder {
                    // SAFETY: a watch of our instance's, removed.
                    unsafe { libc::inotify_rm_watch(watch.as_raw_fd(), wd) };
                }
                log = Some(found);
            }
        }
        if let Some((file, at)) = log.as_mut()
            && send_from(file, at, &mut out, None).is_err()
        {
            return;
        }
        let mut fds = [
            libc::pollfd { fd: watch.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: ended.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 },
        ];
        // SAFETY: three pollfds of ours, waited on with no time limit.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[2].revents != 0 {
            return;
        }
        if fds[0].revents != 0 {
            let mut events = [0u8; 4096];
            // SAFETY: into a buffer of ours, of its length.
            while unsafe { libc::read(watch.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) } > 0 {}
        }
        if fds[1].revents != 0 {
            // (Ended: what it wrote, from where it was, or the whole of a log made as it
            // ended, one that never ran.)
            if let Some((file, mut at)) = log.or_else(|| open().ok().flatten().map(|log| (log, 0))) {
                let _ = send_from(&file, &mut at, &mut out, None);
            }
            return;
        }
    }
}

/// Where the last lines start in the snapshot used for the reply.
fn tail_start(log: &std::fs::File, len: u64, lines: u32) -> std::io::Result<u64> {
    if lines == 0 {
        return Ok(len);
    }
    let from = len.saturating_sub(TAIL_MAX_BYTES);
    let buf = crate::jobs::read_tail(log, len, TAIL_MAX_BYTES)?;
    // (A last line with no newline yet is a line too; the newline that ends the last isn't
    // a line's start.)
    let body = buf.strip_suffix(b"\n").unwrap_or(&buf);
    let starts = body.iter().enumerate().rev().filter(|(_, b)| **b == b'\n').nth(lines.saturating_sub(1) as usize);
    Ok(starts.map_or(from, |(i, _)| from + i as u64 + 1))
}

/// A read has one end. A follower takes a new snapshot at each wake
/// and starts over if the job replaced its output with a shorter error.
fn send_from(log: &std::fs::File, at: &mut u64, out: &mut UnixStream, end: Option<u64>) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    let len = match end {
        Some(len) => len,
        None => {
            let len = log.metadata()?.len();
            if len < *at {
                *at = 0;
            }
            len
        }
    };
    let mut buf = vec![0u8; 64 * 1024];
    while *at < len {
        let n = (len - *at).min(buf.len() as u64) as usize;
        log.read_exact_at(&mut buf[..n], *at)?;
        out.write_all(&buf[..n])?;
        *at += n as u64;
    }
    Ok(())
}
