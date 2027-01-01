//! One local connection represents one decision about an open document.
//! Neither application arguments nor profile files carry the request body.

use crate::{activation, profile::Profile, wire};
use anyhow::{Context, Result, ensure};
use otalk_kit::DocumentRequest;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::Permissions,
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(120);
const LIMIT: usize = 64 * 1024;
type Reply = Result<Value, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    window: Option<u64>,
    body: Value,
}

fn endpoint(profile: &Profile, id: &str) -> Result<std::path::PathBuf> {
    ensure!(crate::desktop::document(id).is_some(), "Choose a document editor.");
    Ok(profile.run()?.join(format!("docs-{id}")))
}

fn same_user(socket: &UnixStream) -> Result<()> {
    wire::local_pid(socket).map(|_| ())
}

fn validate(body: &Value) -> Result<()> {
    ensure!(matches!(body.get("action").and_then(Value::as_str), Some("inspect" | "edit")), "Choose inspect or edit.");
    ensure!(serde_json::to_vec(body)?.len() <= LIMIT, "Keep the document request within 64 KiB.");
    Ok(())
}

pub fn call(profile: &Profile, id: &str, window: Option<&str>) -> Result<Value> {
    let address = endpoint(profile, id)?;
    let window = window.map(str::parse::<u64>).transpose().context("Use the window number.")?;
    let mut bytes = Vec::new();
    std::io::stdin().lock().take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "Keep the document request within 64 KiB.");
    let body = serde_json::from_slice(&bytes).context("Send one JSON object on standard input.")?;
    validate(&body)?;
    let socket = UnixStream::connect(address).context("Open this editor in the same OTalk profile first.")?;
    same_user(&socket)?;
    wire::configure(&socket)?;
    socket.set_read_timeout(Some(WAIT + Duration::from_secs(10)))?;
    wire::send(&socket, &Packet { window, body })?;
    wire::receive::<Reply>(&socket).context("The editor closed or didn’t answer. Check the document before repeating the request.")?.map_err(anyhow::Error::msg)
}

pub fn listen(profile: &Profile, id: &str) -> Result<mpsc::Receiver<DocumentRequest>> {
    let path = endpoint(profile, id)?;
    let guard = profile.lock(&format!("doc-lock-{id}"))?;
    guard.try_lock().context("This editor is already serving requests in the same profile.")?;
    crate::profile::remove_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    activation::until_quit(&listener, guard)?;
    let (send, rx) = mpsc::channel();
    std::thread::Builder::new().name("otalk-document".into()).spawn(move || {
        for next in listener.incoming() {
            let Ok(socket) = next else { break };
            if same_user(&socket).is_err() || wire::configure(&socket).is_err() {
                continue;
            }
            let answer = serve(&socket, &listener, &send).map_err(|e| e.to_string());
            let _ = wire::send(&socket, &answer);
        }
    })?;
    Ok(rx)
}

fn serve(socket: &UnixStream, listener: &(impl AsRawFd + Sync), send: &mpsc::Sender<DocumentRequest>) -> Result<Value> {
    let Packet { window, body } = wire::receive(socket)?;
    validate(&body)?;
    wire::connected(socket, listener, None).map_err(anyhow::Error::msg)?;
    let (finished, signal) = UnixStream::pair()?;
    let (reply, rx) = mpsc::channel();
    let until = Instant::now() + WAIT;
    let cancel = Arc::new(AtomicBool::new(false));
    let response = std::thread::scope(|scope| -> Result<Value> {
        let stop = cancel.clone();
        let monitor = std::thread::Builder::new().name("otalk-document-caller".into()).spawn_scoped(scope, move || {
            if wire::connected(socket, listener, Some((&signal, until))).is_err() {
                stop.store(true, Ordering::Release);
            }
        })?;
        let result = (|| {
            send.send(DocumentRequest { window, body, until, cancel: cancel.clone(), reply }).map_err(|_| anyhow::anyhow!("The editor closed."))?;
            rx.recv_timeout(until.saturating_duration_since(Instant::now())).context("The editor did not reply in time.")?.map_err(anyhow::Error::msg)
        })();
        drop(finished);
        monitor.join().map_err(|_| anyhow::anyhow!("The document request was interrupted."))?;
        result
    });
    cancel.store(true, Ordering::Release);
    let result = response?;
    ensure!(serde_json::to_vec(&result)?.len() <= 1024 * 1024 - 64, "Ask for a smaller part of this document.");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_closed_caller_withdraws_its_request_before_the_next_edit() {
        let (client, host) = UnixStream::pair().unwrap();
        same_user(&host).unwrap();
        let (_keep, listener) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let call = scope.spawn(move || serve(&host, &listener, &tx));
            wire::send(&client, &Packet { window: Some(17), body: json!({"action":"edit","op":"undo"}) }).unwrap();
            let request = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(request.window, Some(17));
            assert_eq!(request.body["op"], "undo");
            drop(client);
            let end = Instant::now() + Duration::from_secs(3);
            while !request.cancel.load(Ordering::Acquire) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(request.cancel.load(Ordering::Acquire));
            drop(request);
            assert!(call.join().unwrap().is_err());
        });
    }
}
