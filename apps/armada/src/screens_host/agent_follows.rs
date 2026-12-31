//! One metadata stream for the listed agent runs on an SSH connection.
//! The inventory decides which names a relay may update. A new list for
//! a run gets a new token, even when the previous relay is still exiting.

use super::{Following, SshPumpChannel, helper_file, sh_escape, shell_runtime};
use crate::transport::{self, ANSWER_WAIT};
use olo_rex_link::screen_wire::{FollowEvent, MAX_JSON_LINE, validate_follow_event};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak, atomic::Ordering};
use std::time::Duration;
use tokio::{sync::watch, time::timeout};

pub(crate) type Watches = BTreeMap<String, Arc<Following>>;

#[derive(Default)]
struct Active {
    next: u64,
    watches: BTreeMap<u64, (String, Arc<Following>)>,
    // Tokens are issued in order, so the first one also expires first.
    waiting: BTreeMap<u64, tokio::time::Instant>,
}

pub(crate) struct AgentFollows {
    desired: watch::Sender<Watches>,
    worker: tokio::task::JoinHandle<()>,
}

impl AgentFollows {
    pub(crate) fn start(
        ssh: Arc<russh::client::Handle<transport::SshClientHandler>>,
        wanted: Watches,
        told: impl Fn(Weak<Following>, String, FollowEvent) + Send + 'static,
        ended: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (desired, updates) = watch::channel(wanted);
        let open = async move {
            let command = format!("exec {} screen follow --armada-runs '{}'", helper_file(), sh_escape(olo_rex_link_carried::ID));
            let line = transport::carried("Olo's screen helper", &command, transport::LinePath::Account).ok()?;
            let channel = transport::Closing::new(ssh.channel_open_session().await.ok()?);
            transport::exec_line(&channel, line).await.ok()?;
            Some(channel)
        };
        let worker = shell_runtime().spawn(serve(open, updates, told, ended));
        Self { desired, worker }
    }

    pub(crate) fn replace(&self, wanted: Watches) {
        self.desired.send_replace(wanted);
    }

    pub(crate) fn ended(&self) -> bool {
        self.desired.is_closed()
    }
}

impl Drop for AgentFollows {
    fn drop(&mut self) {
        // This also drops Closing during open, exec and a stalled write.
        self.worker.abort();
    }
}

async fn send(channel: &mut impl SshPumpChannel, command: serde_json::Value) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(&command).map_err(|_| ())?;
    bytes.push(b'\n');
    if bytes.len() > MAX_JSON_LINE {
        return Err(());
    }
    timeout(ANSWER_WAIT, channel.send_data(&bytes)).await.map_err(|_| ())?
}

async fn reconcile(channel: &mut impl SshPumpChannel, active: &mut Active, mut wanted: Watches, wait: Duration) -> Result<(), ()> {
    let mut stops = Vec::new();
    for (&token, (run, watch)) in &active.watches {
        if wanted.get(run).is_some_and(|next| Arc::ptr_eq(next, watch)) {
            wanted.remove(run);
        } else {
            stops.push(token);
        }
    }
    for token in stops {
        active.waiting.remove(&token);
        active.watches.remove(&token);
        send(channel, serde_json::json!({"stop":token})).await?;
    }
    for (run, watch) in wanted {
        if watch.is_ended() {
            continue;
        }
        active.next = active.next.checked_add(1).ok_or(())?;
        let token = active.next;
        send(channel, serde_json::json!({"watch":token, "run":run, "names":watch.names})).await?;
        active.watches.insert(token, (run, watch));
        active.waiting.insert(token, tokio::time::Instant::now() + wait);
    }
    Ok(())
}

fn finish(active: &mut Active, token: u64, ended: &impl Fn()) {
    active.waiting.remove(&token);
    if let Some((_, watch)) = active.watches.remove(&token) {
        watch.ended.store(true, Ordering::Release);
        ended();
    }
}

fn deliver(active: &mut Active, line: &[u8], told: &impl Fn(Weak<Following>, String, FollowEvent), ended: &impl Fn()) {
    let Some(at) = line.iter().position(|&b| b == b' ') else { return };
    let Some(token) = std::str::from_utf8(&line[..at]).ok().and_then(|s| s.parse::<u64>().ok()) else { return };
    let body = &line[at + 1..];
    if body == b"end" {
        finish(active, token, ended);
        return;
    }
    let Some((run, watch)) = active.watches.get(&token) else { return };
    let Ok(mut event) = serde_json::from_slice::<FollowEvent>(body) else { return };
    if validate_follow_event(&event).is_err() {
        return;
    }
    match &mut event {
        FollowEvent::Snapshot { screens, .. } => {
            active.waiting.remove(&token);
            screens.retain(|s| watch.names.contains(&s.name));
        }
        FollowEvent::Screen { screen } if watch.names.contains(&screen.name) => {}
        FollowEvent::LastUsed { name, .. } | FollowEvent::Gone { name } if watch.names.contains(name) => {}
        _ => return,
    }
    told(Arc::downgrade(watch), run.clone(), event);
}

async fn serve<C: SshPumpChannel>(open: impl Future<Output = Option<C>>, updates: watch::Receiver<Watches>, told: impl Fn(Weak<Following>, String, FollowEvent), ended: impl Fn()) {
    // Drop the receiver before telling the window. Its next selection
    // can open a fresh channel even if the helper refused our header.
    stream(open, updates, told, &ended, ANSWER_WAIT).await;
    ended();
}

async fn stream<C: SshPumpChannel>(
    open: impl Future<Output = Option<C>>,
    mut updates: watch::Receiver<Watches>,
    told: impl Fn(Weak<Following>, String, FollowEvent),
    ended: &impl Fn(),
    wait: Duration,
) {
    let deadline = tokio::time::Instant::now() + ANSWER_WAIT;
    let Ok(Some(mut channel)) = tokio::time::timeout_at(deadline, open).await else { return };
    let mut active = Active::default();
    let mut ready = false;
    let mut line = Vec::new();
    loop {
        // A quiet screen needs no wake after its first complete snapshot.
        let first = active.waiting.first_key_value().map(|(&token, &at)| (token, at));
        tokio::select! {
            _ = tokio::time::sleep_until(first.map_or(deadline, |(_, at)| at)), if !ready || first.is_some() => {
                let Some((token, _)) = first else { return };
                finish(&mut active, token, ended);
                if send(&mut channel, serde_json::json!({"stop":token})).await.is_err() { return }
            }
            changed = updates.changed(), if ready => {
                if changed.is_err() { return }
                let wanted = updates.borrow_and_update().clone();
                if reconcile(&mut channel, &mut active, wanted, wait).await.is_err() { return }
            }
            msg = channel.next_msg() => match msg {
                Some(russh::ChannelMsg::Data { data }) => {
                    for part in data.split_inclusive(|&byte| byte == b'\n') {
                        // The largest decimal token has 20 digits. Include its
                        // space in addition to the helper's bounded line.
                        if line.len() + part.len() > MAX_JSON_LINE + 21 { return }
                        line.extend_from_slice(part);
                        if !part.ends_with(b"\n") { continue }
                        line.pop();
                        if ready {
                            deliver(&mut active, &line, &told, ended);
                        } else {
                            if line != b"ready 1" { return }
                            ready = true;
                            let wanted = updates.borrow_and_update().clone();
                            if reconcile(&mut channel, &mut active, wanted, wait).await.is_err() { return }
                        }
                        line.clear();
                    }
                }
                Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close | russh::ChannelMsg::Failure) | None => return,
                Some(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
