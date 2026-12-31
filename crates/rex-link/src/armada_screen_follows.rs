//! Armada keeps one SSH session for the listed runs' screen changes. Each
//! run still has its own daemon relay and its own helper in the sandbox.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    process::Stdio,
};

use olo_rex_link::screen_wire::{FollowEvent, MAX_JSON_LINE, PROTO, valid_screen_name, validate_follow_event};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::JoinHandle,
};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Command {
    Watch { watch: u64, run: String, names: BTreeSet<String> },
    Stop { stop: u64 },
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Armada screen follow")
}

async fn line(input: &mut BufReader<impl AsyncRead + Unpin>) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let n = input.take(MAX_JSON_LINE as u64 + 1).read_until(b'\n', &mut bytes).await?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_JSON_LINE || bytes.last() != Some(&b'\n') {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

type Packet = (u64, Option<Vec<u8>>);

/// The tag comes from the subscription, never from the sandbox's output.
async fn forward(input: impl AsyncRead + Unpin, token: u64, names: BTreeSet<String>, queue: &mpsc::Sender<Packet>) -> io::Result<()> {
    let mut input = BufReader::new(input);
    while let Some(bytes) = line(&mut input).await? {
        let mut event: FollowEvent = serde_json::from_slice(&bytes)?;
        validate_follow_event(&event)?;
        match &mut event {
            FollowEvent::Snapshot { proto, status, screens } => {
                if *proto != PROTO {
                    return Err(invalid());
                }
                // An empty snapshot clears old rows. The account supplies its own status.
                screens.retain(|s| names.contains(&s.name));
                *status = Default::default();
            }
            FollowEvent::Screen { screen } if names.contains(&screen.name) => {}
            FollowEvent::LastUsed { name, .. } | FollowEvent::Gone { name } if names.contains(name) => {}
            _ => continue,
        }
        let mut packet = format!("{token} ").into_bytes();
        let prefix = packet.len();
        serde_json::to_writer(&mut packet, &event)?;
        packet.push(b'\n');
        if packet.len() - prefix > MAX_JSON_LINE {
            return Err(invalid());
        }
        if queue.send((token, Some(packet))).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn serve<R, W, A, G>(input: R, mut output: W, mut open: impl FnMut(&str) -> io::Result<(A, G)>) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    A: AsyncRead + Unpin + Send + 'static,
    G: Send + 'static,
{
    let mut input = BufReader::new(input);
    let (tx, mut rx) = mpsc::channel::<Packet>(4);
    // These two futures run on the same task. Neither borrows the table
    // while awaiting I/O. A completed relay leaves no stale subscription.
    let watches = RefCell::new(BTreeMap::<u64, (String, JoinHandle<()>)>::new());
    let commands = async {
        let mut last = 0;
        while let Some(bytes) = line(&mut input).await? {
            let command = serde_json::from_slice(&bytes)?;
            let stop = match &command {
                Command::Stop { stop } => Some(*stop),
                Command::Watch { watch, run, names } => {
                    if *watch <= last || run.is_empty() || run.len() > 64 || !run.bytes().all(|c| c.is_ascii_alphanumeric()) || names.is_empty() || !names.iter().all(|name| valid_screen_name(name)) {
                        return Err(invalid());
                    }
                    last = *watch;
                    watches.borrow().iter().find_map(|(&id, (current, _))| (current == run).then_some(id))
                }
            };
            let stopped = stop.and_then(|id| watches.borrow_mut().remove(&id));
            if let Some((_, task)) = stopped {
                task.abort();
                let _ = task.await;
            }
            if let Command::Watch { watch, run, names } = command {
                let (queue, opened) = (tx.clone(), open(&run));
                let task = tokio::spawn(async move {
                    if let Ok((reader, _guard)) = opened {
                        let _ = forward(reader, watch, names, &queue).await;
                    }
                    let _ = queue.send((watch, None)).await;
                });
                watches.borrow_mut().insert(watch, (run, task));
            }
        }
        Ok(())
    };
    // Keep reading stops and EOF even if the SSH peer stops draining output.
    let replies = async {
        output.write_all(b"ready 1\n").await?;
        output.flush().await?;
        while let Some((watch, line)) = rx.recv().await {
            if !watches.borrow().contains_key(&watch) {
                continue;
            }
            let bytes = line.unwrap_or_else(|| {
                watches.borrow_mut().remove(&watch);
                format!("{watch} end\n").into_bytes()
            });
            output.write_all(&bytes).await?;
            output.flush().await?;
        }
        Ok(())
    };
    let result = tokio::select! { r = commands => r, r = replies => r };
    for (_, task) in watches.into_inner().into_values() {
        task.abort();
        let _ = task.await;
    }
    result
}

/// Use the same executable search order as Armada's armadad_cmd.
fn daemon() -> PathBuf {
    use rustix::fs::{self, Access, AtFlags};
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/bin/olo-armadad"))
        .into_iter()
        .chain([PathBuf::from("/usr/local/bin/olo-armadad")])
        .find(|path| fs::accessat(fs::CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok())
        .unwrap_or_else(|| "olo-armadad".into())
}

pub(super) fn run(helper: &str) -> io::Result<()> {
    if helper.len() != 16 || !helper.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let command = daemon();
    let result = rt.block_on(async {
        serve(tokio::io::stdin(), tokio::io::stdout(), |run| {
            let mut child =
                tokio::process::Command::new(&command).args(["screen-relay", run, helper, "follow"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
            Ok((child.stdout.take().ok_or_else(invalid)?, child))
        })
        .await
    });
    // Pipe I/O can still be waiting for the SSH peer. The relays have ended.
    rt.shutdown_background();
    result
}
