//! A profile serves reports while Rex waits for approval. Changes run in
//! order. The sandbox and preview never receive this socket.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use otalk_kit::terminal_automation::{self, Intent};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{activation, profile::Profile, wire};

const WAIT: Duration = Duration::from_secs(150);
const LIMIT: u64 = 64 * 1024;
const WAITING: usize = 8;

#[derive(Serialize, Deserialize)]
enum Request {
    Inventory,
    Commands,
    Keymap,
    Perform(Intent),
}

type Reply = std::result::Result<Value, String>;
type Complete = Box<dyn FnOnce(Result<terminal_automation::Outcome, String>) + Send>;

struct Change {
    stream: UnixStream,
    intent: Intent,
    until: Instant,
}

pub fn listen(profile: &Profile) -> Result<()> {
    let guard = profile.lock("terminal-automation")?;
    guard.try_lock().context("This terminal profile is already open.")?;
    let path = profile.run()?.join("terminal");
    crate::profile::remove_socket(&path)?;
    let listener = UnixListener::bind(path)?;
    activation::until_quit(&listener, guard)?;
    let _ = serve(listener, report, terminal_automation::submit_until)?;
    Ok(())
}

fn report(request: Request) -> Reply {
    match request {
        Request::Inventory => serde_json::to_value(terminal_automation::inventory()?).map_err(|e| e.to_string()),
        Request::Commands => terminal_automation::command_report(),
        Request::Keymap => terminal_automation::keymap_report(),
        Request::Perform(_) => unreachable!("the change queue owns perform requests"),
    }
}

fn serve<S>(listener: UnixListener, read: fn(Request) -> Reply, submit: impl Fn(Instant, Intent, Complete) -> Result<S, String> + Send + 'static) -> Result<[std::thread::JoinHandle<()>; 2]> {
    let monitor = listener.try_clone()?;
    let (jobs, queue) = mpsc::sync_channel::<Change>(WAITING);
    let worker = std::thread::Builder::new().name("otalk-rex-perform".into()).spawn(move || {
        for Change { stream, intent, until } in queue {
            let reply = perform(&stream, &monitor, until, |done| submit(until, intent, done));
            let _ = wire::send(&stream, &reply);
        }
    })?;
    let reader = std::thread::Builder::new().name("otalk-rex-request".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            if wire::configure(&stream).is_err() {
                continue;
            }
            let until = Instant::now() + WAIT;
            let reply = match wire::receive::<Request>(&stream) {
                Err(_) => Err("Check the Rex request and its argument types.".to_owned()),
                Ok(Request::Perform(intent)) => {
                    // Never wait for a slot here. Reports still need the listener
                    // when a confirmation is open and the change queue is full.
                    let (job, error) = match jobs.try_send(Change { stream, intent, until }) {
                        Ok(()) => continue,
                        Err(mpsc::TrySendError::Full(job)) => (job, "Wait for an earlier Rex request to finish."),
                        Err(mpsc::TrySendError::Disconnected(job)) => (job, "Rex stopped before it could reply."),
                    };
                    let _ = wire::send(&job.stream, &Reply::Err(error.to_owned()));
                    continue;
                }
                Ok(query) => connected(&stream, &listener, None).and_then(|()| read(query)),
            };
            let _ = wire::send(&stream, &reply);
        }
    })?;
    Ok([reader, worker])
}

fn perform<S>(stream: &UnixStream, listener: &UnixListener, until: Instant, submit: impl FnOnce(Complete) -> Result<S, String>) -> Reply {
    // A queued caller may have gone away. Its time waiting for the front
    // of the queue counts against the same deadline as its confirmation.
    connected(stream, listener, None)?;
    if Instant::now() >= until {
        return serde_json::to_value(terminal_automation::Outcome::Interrupted {
            completed: 0,
            results: Vec::new(),
            operation: 1,
            status: terminal_automation::Status::NotStarted,
            reason: "The request expired.".into(),
        })
        .map_err(|e| e.to_string());
    }
    let (send, receive) = mpsc::sync_channel(1);
    let (signal, completion) = UnixStream::pair().map_err(|e| e.to_string())?;
    let _submission = submit(Box::new(move |result| {
        let _ = send.send(result);
        drop(signal);
    }))?;
    // Dropping this submission cancels only this caller's pending work.
    connected(stream, listener, Some((&completion, until + Duration::from_secs(2))))?;
    let result = receive.try_recv().map_err(|_| "Rex stopped before it could reply.".to_owned())??;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// Check for a full hangup, optionally waiting for a provider. A caller
/// can finish writing and still read its reply. The listener shuts down
/// when the last workspace exits, even if Rex stays to serve the clipboard.
fn connected(caller: &UnixStream, listener: &impl AsRawFd, wait: Option<(&UnixStream, Instant)>) -> Result<(), String> {
    let descriptors = [caller.as_raw_fd(), listener.as_raw_fd(), wait.map_or(-1, |(signal, _)| signal.as_raw_fd())];
    let mut fds = descriptors.map(|fd| libc::pollfd { fd, events: 0, revents: 0 });
    loop {
        let millis = if let Some((_, until)) = wait {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Rex didn’t finish in time. Check the workspace before trying again.".into());
            }
            remaining.as_millis().clamp(1, i32::MAX as u128) as i32
        } else {
            0
        };
        // SAFETY: The borrowed descriptors stay open. poll ignores a negative
        // descriptor when there is no completion signal to wait for.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
        if fds[0].revents != 0 {
            return Err("The caller disconnected.".into());
        }
        if fds[1].revents != 0 {
            return Err("The Rex workspace closed.".into());
        }
        if wait.is_none() || fds[2].revents != 0 {
            return Ok(());
        }
    }
}

fn read_intent(input: impl Read) -> Result<Intent> {
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "Keep the Rex request within 64 KiB.");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Supply one Rex intent as JSON with the documented arguments."))
}

pub fn call(profile: &Profile, verb: &str) -> Result<Value> {
    let request = match verb {
        "inventory" => Request::Inventory,
        "commands" => Request::Commands,
        "keymap" => Request::Keymap,
        "perform" => Request::Perform(read_intent(std::io::stdin().lock())?),
        _ => anyhow::bail!("Unknown Rex command."),
    };
    let stream = UnixStream::connect(profile.run()?.join("terminal")).context("Open Rex in this OTalk profile first.")?;
    wire::configure(&stream)?;
    stream.set_read_timeout(Some(WAIT + Duration::from_secs(10)))?;
    wire::send(&stream, &request)?;
    wire::receive::<Reply>(&stream)?.map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_can_finish_writing_but_hangup_ends_the_wait() {
        let (caller, request) = UnixStream::pair().unwrap();
        let (_live, monitor) = UnixStream::pair().unwrap();
        let (sender, completion) = UnixStream::pair().unwrap();
        caller.shutdown(std::net::Shutdown::Write).unwrap();
        drop(sender);
        let until = Instant::now() + Duration::from_secs(2);
        connected(&request, &monitor, None).unwrap();
        connected(&request, &monitor, Some((&completion, until))).unwrap();
        let (_sender, pending) = UnixStream::pair().unwrap();
        assert!(connected(&request, &monitor, Some((&pending, Instant::now()))).unwrap_err().contains("in time"));
        drop(caller);
        assert!(connected(&request, &monitor, None).unwrap_err().contains("disconnected"));
        assert!(connected(&request, &monitor, Some((&pending, until))).unwrap_err().contains("disconnected"));
    }

    struct Submitted(String, mpsc::Sender<String>);

    impl Drop for Submitted {
        fn drop(&mut self) {
            let _ = self.1.send(self.0.clone());
        }
    }

    fn change(name: &str) -> Request {
        Request::Perform(Intent::NewRexSessionIntent { name: Some(name.to_owned()), host: None, folder: None, command: None })
    }

    #[test]
    fn reports_pass_a_full_queue_and_only_the_disconnected_caller_is_cancelled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("terminal");
        let listener = UnixListener::bind(&path)?;
        let close = listener.try_clone()?;
        let guard = Duration::from_secs(5);
        let (started, calls) = mpsc::channel();
        let (ended, dropped) = mpsc::channel();
        let threads = serve(
            listener,
            |request| match request {
                Request::Inventory => Ok(Value::from("hosts")),
                Request::Commands => Ok(Value::from("commands")),
                Request::Keymap => Ok(Value::from("bindings")),
                Request::Perform(_) => panic!("the report worker received a change"),
            },
            move |deadline, intent, done| {
                let Intent::NewRexSessionIntent { name: Some(name), .. } = intent else { panic!("unexpected intent") };
                started.send((name.clone(), deadline, done)).unwrap();
                Ok(Submitted(name, ended.clone()))
            },
        )?;
        let ask = |request| -> Result<UnixStream> {
            let client = UnixStream::connect(&path)?;
            wire::configure(&client)?;
            client.set_read_timeout(Some(guard))?;
            wire::send(&client, &request)?;
            client.shutdown(std::net::Shutdown::Write)?;
            Ok(client)
        };
        let first = ask(change("first"))?;
        let (id, _, late) = calls.recv_timeout(guard)?;
        assert_eq!(id, "first");
        let mut waiting = Vec::new();
        for index in 0..WAITING {
            waiting.push(ask(change(&index.to_string()))?);
        }
        let busy = wire::receive::<Reply>(&ask(change("overflow"))?)?;
        assert!(busy.unwrap_err().contains("earlier"));
        for (query, answer) in [(Request::Inventory, "hosts"), (Request::Commands, "commands"), (Request::Keymap, "bindings")] {
            assert_eq!(wire::receive::<Reply>(&ask(query)?)?, Ok(Value::from(answer)));
            assert!(calls.try_recv().is_err());
            assert!(dropped.try_recv().is_err());
        }
        let latest = Instant::now() + WAIT;
        // A caller in the middle of the queue goes away before its turn.
        // Dropping the front caller must dismiss only its own prompt.
        drop(waiting.remove(1));
        drop(first);
        assert_eq!(dropped.recv_timeout(guard)?, "first");
        let mut late = Some(late);
        for (index, caller) in (0..WAITING).filter(|&i| i != 1).zip(waiting) {
            let (id, deadline, finish) = calls.recv_timeout(guard)?;
            assert_eq!(id, index.to_string());
            assert!(deadline <= latest, "waiting in the queue restarted the deadline");
            if let Some(finish_first) = late.take() {
                finish_first(Err("late reply".into()));
            }
            assert!(dropped.try_recv().is_err());
            assert!(calls.try_recv().is_err());
            finish(Ok(terminal_automation::Outcome::Actions { results: vec![Value::from(index)] }));
            let result = wire::receive::<Reply>(&caller)?.unwrap();
            assert_eq!(result["results"][0], index);
            assert_eq!(dropped.recv_timeout(guard)?, id);
        }
        let active = ask(change("closing"))?;
        let (id, _, _held) = calls.recv_timeout(guard)?;
        assert_eq!(id, "closing");
        let queued = ask(change("queued"))?;
        assert!(wire::receive::<Reply>(&ask(Request::Inventory)?)?.is_ok());
        // SAFETY: This is the test's own cloned listener, still open here.
        assert_eq!(unsafe { libc::shutdown(close.as_raw_fd(), libc::SHUT_RDWR) }, 0);
        assert_eq!(dropped.recv_timeout(guard)?, "closing");
        for client in [active, queued] {
            assert!(wire::receive::<Reply>(&client)?.unwrap_err().contains("closed"));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(calls.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn an_expired_queued_change_never_reaches_the_provider() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = UnixListener::bind(dir.path().join("terminal"))?;
        let (_caller, stream) = UnixStream::pair()?;
        let result = perform::<()>(&stream, &listener, Instant::now(), |_| panic!("expired change was submitted")).unwrap();
        assert_eq!(result["status"], "not_started");
        assert_eq!(result["completed"], 0);
        assert_eq!(result["operation"], 1);
        Ok(())
    }

    #[test]
    fn accept_one_typed_intent_and_keep_input_out_of_errors() {
        let request = br#"{"intent":"GetRexSessionsIntent","onlyCurrent":true}"#;
        assert!(matches!(read_intent(request.as_slice()).unwrap(), Intent::GetRexSessionsIntent { only_current: true }));
        for malformed in
            [br#"{"intent":"GetRexSessionsIntent","unexpected":"private"}"#.as_slice(), br#"{"intent":"RunRexCommandIntent","command":"private"} {}"#.as_slice(), &vec![b' '; LIMIT as usize + 1]]
        {
            let err = read_intent(malformed).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
    }
}

/// The Rex CLI runs REX_APP with either no arguments or one absolute
/// local folder. Only use this convention when it points at this binary.
pub fn app_arguments(args: Vec<String>) -> Vec<String> {
    if !matches!(args.as_slice(), [] | [_]) || args.first().is_some_and(|p| !std::path::Path::new(p).is_absolute()) {
        return args;
    }
    let Some(program) = std::env::var_os("REX_APP") else { return args };
    let Ok(path) = std::fs::canonicalize(program) else { return args };
    if std::env::current_exe().ok().as_ref() != Some(&path) {
        return args;
    }
    let mut activation = Vec::new();
    if let Ok(root) = std::env::var("OLO_REX_PROFILE") {
        activation.extend(["--profile".into(), root]);
    }
    activation.extend(["open".into(), "rex".into()]);
    activation.extend(args);
    activation
}
