//! A publisher holds the app's launch lock from the last window count
//! until active.json has been replaced or the edit has been abandoned.

use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use otalk_kit::Barrier;
use otalk_package::Candidate;
use serde::{Deserialize, Serialize};

use crate::{profile::Profile, wire};

const READY: Duration = Duration::from_secs(25);
const DECISION: Duration = Duration::from_secs(45);
const FINISH: Duration = Duration::from_secs(20);

type Answer = Result<(), String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    id: String,
    revision: String,
}

fn reply(socket: &UnixStream, timeout: Duration) -> Result<()> {
    socket.set_read_timeout(Some(timeout))?;
    wire::receive::<Answer>(socket)?.map_err(anyhow::Error::msg)
}

fn endpoint(profile: &Profile, id: &str, private: bool) -> Result<PathBuf> {
    let hash = blake3::hash(id.as_bytes());
    let kind = if private { "hidden" } else { "normal" };
    Ok(profile.run()?.join(format!("{kind}-{}", &hash.to_hex()[..24])))
}

/// Only the registered nonprivate instance in this profile can name
/// a window to put a permission question over.
pub(crate) fn check_window(profile: &Profile, id: &str, caller: &UnixStream) -> Result<()> {
    let registered = UnixStream::connect(endpoint(profile, id, false)?).context("The requesting app closed.")?;
    ensure!(wire::local_pid(&registered)? == wire::local_pid(caller)?, "Only the open app can name a review window.");
    wire::reviewing(caller, None)
}

pub fn launch_lock(profile: &Profile, id: &str) -> Result<File> {
    profile.registry().active_path(id)?;
    let gate = profile.lock(&format!("launch-{id}"))?;
    gate.lock()?;
    recover(profile, id)?;
    Ok(gate)
}

/// A durable receipt can outlive the publisher and every voting window.
/// With the launch gate held, no publisher can still be waiting for votes.
fn recover(profile: &Profile, id: &str) -> Result<()> {
    let pending = profile.root.join(id).join("voting");
    if !pending.try_exists()? {
        return Ok(());
    }
    let proposed = String::from_utf8(crate::profile::read(&pending, 64)?)?;
    ensure!(proposed.len() == 64 && proposed.bytes().all(|c| c.is_ascii_hexdigit()), "Invalid activation record for {id}.");
    let registry = profile.registry();
    let status = registry.status(id)?;
    if status.installed && status.enabled && status.revision == proposed && status.working.as_ref() != Some(&proposed) && !decision_for(profile, id, &proposed, false)? {
        registry.rendered(id, &proposed, false)?;
    }
    std::fs::remove_file(pending)?;
    Ok(())
}

/// A process can serve the clipboard long after its last window closes.
/// Stop accepting requests before another process claims the endpoint.
pub fn until_quit(listener: &UnixListener, guard: File) -> Result<()> {
    let close = listener.try_clone()?;
    olo_kit::on_looper_exit(move || stop_listening(close, guard));
    Ok(())
}

fn stop_listening(listener: UnixListener, guard: File) {
    // SAFETY: The cloned descriptor stays open until shutdown wakes
    // the accept call on the other thread.
    unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
    drop(guard);
}

pub fn register(profile: &Profile, id: &str, private: bool) -> Result<Option<mpsc::Receiver<Barrier>>> {
    let guard = profile.lock(&format!("host-{}-{id}", u8::from(private)))?;
    match guard.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    let path = endpoint(profile, id, private)?;
    crate::profile::remove_socket(&path)?;
    let listener = UnixListener::bind(path)?;
    until_quit(&listener, guard)?;
    let (tx, rx) = mpsc::channel();
    let id = id.to_owned();
    let profile = profile.clone();
    std::thread::Builder::new().name("otalk-window-barrier".into()).spawn(move || {
        for peer in listener.incoming() {
            let Ok(socket) = peer else { break };
            let result = participant(&socket, &profile, &id, &tx);
            if let Err(error) = result {
                let _ = wire::send(&socket, &Answer::Err(error.to_string()));
            }
        }
    })?;
    Ok(Some(rx))
}

fn participant(socket: &UnixStream, profile: &Profile, id: &str, send: &mpsc::Sender<Barrier>) -> Result<()> {
    wire::configure(socket)?;
    let proposed: Proposal = wire::receive(socket)?;
    ensure!(proposed.id == id && proposed.revision.len() == 64 && proposed.revision.bytes().all(|b| b.is_ascii_hexdigit()), "The proposed revision does not match this window.");
    let (ready, prepared) = mpsc::channel();
    let (decision, published) = mpsc::channel();
    let (complete, done) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    send.send(Barrier { ready, published, complete, resume }).map_err(|_| anyhow::anyhow!("The window closed before activation."))?;
    let vote = prepared.recv_timeout(READY).context("The window is busy. Finish the current edit and retry.")?;
    wire::send(socket, &vote)?;
    if vote.is_err() {
        return Ok(());
    }
    // Other windows may still be waiting for the input method. Confirm
    // our vote again once all of them have reached a safe point.
    reply(socket, READY + DECISION)?;
    wire::send(socket, &Answer::Ok(()))?;
    // The publisher may have crashed after replacing active.json.
    let signal = reply(socket, DECISION);
    let committed = profile.registry().status(id).is_ok_and(|r| r.installed && r.enabled && r.revision == proposed.revision);
    let decision_result = if committed { Ok(()) } else { Err(signal.err().map(|e| e.to_string()).unwrap_or_else(|| "The revision did not become active.".into())) };
    let finish = (|| -> Result<()> {
        decision.send(decision_result).map_err(|_| anyhow::anyhow!("The window closed during activation."))?;
        let result = done.recv_timeout(FINISH).context("No window confirmed the switch.")?;
        wire::send(socket, &result)?;
        if committed {
            reply(socket, FINISH + DECISION)?;
        }
        Ok(())
    })();
    if !committed {
        return finish;
    }
    let result = match finish {
        Ok(()) => Ok(()),
        Err(error) => {
            // Recovery cannot wait for a suspended publisher. Whichever side
            // durably creates the outcome first decides for every window.
            let reg = profile.registry();
            let accepted = decision_for(profile, id, &proposed.revision, false)?;
            if let Ok(status) = reg.status(id)
                && status.revision == proposed.revision
                && status.installed
                && status.enabled
                && (status.working.as_ref() == Some(&status.revision) || accepted)
            {
                Ok(())
            } else {
                let _ = reg.rendered(id, &proposed.revision, false);
                Err(error.to_string())
            }
        }
    };
    let _ = release.send(result);
    Ok(())
}

/// The same immutable decision covers normal and private windows. A timed
/// out participant can record failure even while the publisher is suspended.
fn decision_for(profile: &Profile, id: &str, revision: &str, accept: bool) -> Result<bool> {
    ensure!(revision.len() == 64 && revision.bytes().all(|b| b.is_ascii_hexdigit()), "Invalid revision.");
    let dir = profile.root.join(id).join("decisions");
    crate::profile::private(&dir)?;
    let path = dir.join(revision);
    if path.try_exists()? {
        return Ok(crate::profile::read(&path, 6)? == b"accept");
    }
    let directory = File::open(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    file.write_all(if accept { b"accept" } else { b"abort" })?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => {
            directory.sync_all()?;
            Ok(accept)
        }
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(crate::profile::read(&path, 6)? == b"accept"),
        Err(e) => Err(e.into()),
    }
}

/// Publishing the file and syncing its directory are two separate steps.
/// A reader may already have seen the decision when the sync fails.
fn resolve_vote(mut vote: Answer, mut decide: impl FnMut(bool) -> Result<bool>) -> Result<Answer> {
    let accepted = match decide(vote.is_ok()) {
        Ok(accepted) => accepted,
        Err(error) => {
            vote = Err(error.to_string());
            decide(false)?
        }
    };
    Ok(if accepted { Ok(()) } else { vote.and(Err("A window abandoned the proposed revision.".into())) })
}

/// A publisher receives only readiness and the outcome of staging.
/// No window state is serialized on this channel, including private windows.
pub fn coordinate(root: &Path, candidate: &Candidate) -> Result<otalk_package::Finish> {
    let receipt = candidate.receipt();
    let profile = Profile::new(Some(root))?;
    let owner = crate::broker::Broker::acquire(&profile)?;
    let gate = launch_lock(&profile, &receipt.id)?;
    let mut windows = Vec::new();
    for private in [false, true] {
        let address = endpoint(&profile, &receipt.id, private)?;
        let socket = match UnixStream::connect(address) {
            Ok(socket) => socket,
            Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
                let host = profile.lock(&format!("host-{}-{}", u8::from(private), receipt.id))?;
                if host.try_lock().is_err() {
                    bail!("The window host cannot accept edits. Close it or try again.");
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        wire::configure(&socket)?;
        wire::send(&socket, &Proposal { id: receipt.id.clone(), revision: receipt.revision.clone() })?;
        windows.push(socket);
    }
    confirm(&windows, READY + Duration::from_secs(1))?;
    // A cold install has no voters. Only a live change needs recovery
    // if every process exits between publication and the final vote.
    let pending = profile.root.join(&receipt.id).join("voting");
    if !windows.is_empty() {
        let dir = profile.root.join(&receipt.id).join("decisions");
        crate::profile::private(&dir)?;
        tempfile::tempfile_in(&dir).context("The windows cannot save an activation decision.")?;
        crate::profile::replace(&pending, receipt.revision.as_bytes())?;
    }
    // Hold back record and grant writes from the last input comparison
    // through the replacement of active.json. Staging needs writes again.
    let freeze = File::open(profile.records()?)?;
    freeze.try_lock().context("Records are changing. Check the draft again.")?;
    let id = receipt.id.clone();
    let revision = receipt.revision.clone();
    Ok(Box::new(move |committed| {
        drop(freeze);
        let _owner = owner;
        let result: Answer = if committed { Ok(()) } else { Err("Activation cancelled.".into()) };
        for socket in &windows {
            let _ = wire::send(socket, &result);
        }
        let mut outcome = Ok(());
        if committed {
            let deadline = Instant::now() + FINISH + Duration::from_secs(1);
            let mut release = Ok(());
            for socket in &windows {
                if let Err(e) = reply(socket, deadline.saturating_duration_since(Instant::now())) {
                    release = Err(e.to_string());
                }
            }
            if !windows.is_empty() {
                release = match resolve_vote(release, |accept| decision_for(&profile, &id, &revision, accept)) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        // Keep voting in place. The participants and the next
                        // launch will consult the same immutable decision.
                        return Err(error.context(format!("Could not confirm the activation of {id}. Reopen the app and check its status.")));
                    }
                };
            }
            if release.is_err() {
                match profile.registry().rendered(&id, &revision, false) {
                    Ok(previous) if previous.enabled => {
                        let binding = crate::broker::Broker::acquire(&profile).and_then(|owner| {
                            let prior = crate::broker::load(&profile, &id, false)?;
                            owner.connect(&prior, false)?;
                            Ok(())
                        });
                        if let Err(e) = binding {
                            eprintln!("Reopen {id} to reconnect the previous revision. {e}");
                        }
                    }
                    Ok(_) => (),
                    Err(e) => release = Err(format!("The windows rejected the change. Reopen {id} to recover its previous revision. {e}")),
                }
            }
            for socket in &windows {
                let _ = wire::send(socket, &release);
            }
            outcome = release.map_err(anyhow::Error::msg);
        }
        if !windows.is_empty()
            && (!committed
                || crate::profile::read(&profile.root.join(&id).join("decisions").join(&revision), 6).is_ok_and(|v| v == b"accept")
                || profile.registry().status(&id).is_ok_and(|s| !s.enabled || s.revision != revision))
        {
            let _ = std::fs::remove_file(&pending);
        }
        drop(gate);
        outcome
    }))
}

fn confirm(windows: &[UnixStream], wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    for socket in windows {
        reply(socket, deadline.saturating_duration_since(Instant::now()))?;
    }
    for socket in windows {
        wire::send(socket, &Answer::Ok(()))?;
    }
    for socket in windows {
        reply(socket, deadline.saturating_duration_since(Instant::now()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lingering_clipboard_releases_its_window_registration() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("two")))?;
        let guard = profile.lock("host-0-hours")?;
        guard.lock()?;
        let path = endpoint(&profile, "hours", false)?;
        let listener = UnixListener::bind(&path)?;
        let (_window, caller) = UnixStream::pair()?;
        check_window(&profile, "hours", &caller)?;
        assert!(check_window(&profile, "billing", &caller).is_err());
        let next = profile.lock("host-0-hours")?;
        assert!(next.try_lock().is_err());
        stop_listening(listener.try_clone()?, guard);
        assert!(check_window(&profile, "hours", &caller).is_err());
        next.try_lock()?;
        assert_eq!(UnixStream::connect(&path).unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        crate::profile::remove_socket(&path)?;
        let replacement = UnixListener::bind(&path)?;
        let _peer = UnixStream::connect(&path)?;
        replacement.accept()?;
        Ok(())
    }

    #[test]
    fn a_late_sync_error_does_not_reverse_a_visible_acceptance() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("one")))?;
        for published in [false, true] {
            let revision = if published { "a" } else { "b" }.repeat(64);
            let result = resolve_vote(Ok(()), |accept| {
                if accept {
                    if published {
                        assert!(decision_for(&profile, "hours", &revision, true)?);
                    }
                    bail!("Directory sync failed.");
                }
                decision_for(&profile, "hours", &revision, false)
            })?;
            assert_eq!(result.is_ok(), published);
            assert_eq!(decision_for(&profile, "hours", &revision, !published)?, published);
        }
        assert!(resolve_vote(Ok(()), |_| bail!("No access to decisions.")).is_err());
        Ok(())
    }

    #[test]
    fn restart_after_all_voters_and_publisher_disappear() -> Result<()> {
        for accepted in [false, true] {
            let tmp = tempfile::tempdir()?;
            let profile = Profile::new(Some(&tmp.path().join("one")))?;
            let registry = profile.registry();
            let draft = registry.propose(otalk_package::Package::create("test", "Counter", "test")?)?;
            let first = otalk_tools::activate(&registry, &draft, "test")?;
            registry.rendered("test", &first.revision, true)?;
            let mut edit = registry.edit("test")?;
            edit.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Second version\n");
            let second = otalk_tools::activate(&registry, &edit, "edit")?;
            assert_ne!(first.revision, second.revision);
            let path = profile.root.join("test/voting");
            crate::profile::replace(&path, second.revision.as_bytes())?;
            if accepted {
                assert!(decision_for(&profile, "test", &second.revision, true)?);
            }
            let expected = if accepted { &second.revision } else { &first.revision };
            for _ in 0..2 {
                let _lease = launch_lock(&profile, "test")?;
                assert_eq!(&registry.status("test")?.revision, expected);
                assert!(!path.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn first_durable_decision_survives_a_suspended_publisher() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("one")))?;
        let _publisher = launch_lock(&profile, "hours")?;
        let failed = "1".repeat(64);
        let passed = "2".repeat(64);
        assert!(!decision_for(&profile, "hours", &failed, false)?);
        assert!(!decision_for(&profile, "hours", &failed, true)?);
        assert!(decision_for(&profile, "hours", &passed, true)?);
        use std::os::unix::fs::PermissionsExt;
        let dir = profile.root.join("hours/decisions");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))?;
        assert!(decision_for(&profile, "hours", &passed, false)?);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn a_lost_participant_blocks_publication_even_after_its_first_vote() -> Result<()> {
        let (first, closed) = UnixStream::pair()?;
        let (other, second) = UnixStream::pair()?;
        wire::send(&closed, &Answer::Ok(()))?;
        drop(closed);
        wire::send(&second, &Answer::Ok(()))?;
        assert!(confirm(&[first, other], Duration::from_millis(500)).is_err());
        Ok(())
    }

    #[test]
    fn abandoned_edit_releases_a_waiting_window() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("one")))?;
        let (publisher, app) = UnixStream::pair()?;
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|threads| -> Result<()> {
            let window = threads.spawn(|| participant(&app, &profile, "hours", &tx));
            wire::send(&publisher, &Proposal { id: "hours".into(), revision: "a".repeat(64) })?;
            let barrier = rx.recv_timeout(Duration::from_secs(1))?;
            barrier.ready.send(Ok(())).unwrap();
            confirm(std::slice::from_ref(&publisher), Duration::from_secs(1))?;
            drop(publisher);
            assert!(barrier.published.recv_timeout(Duration::from_secs(2))?.is_err());
            drop(barrier);
            assert!(window.join().unwrap().is_err());
            Ok(())
        })
    }
}
