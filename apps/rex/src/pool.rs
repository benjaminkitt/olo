//! A far host's Token Manager, as Olo Rex Client shows and manages it: the
//! Token Manager app's own window of that host and everything it does there
//! (`olo_pool_ui::remote`, which Olo Agent Armada uses for its hosts
//! too), reached over the host's SSH connection as Rex has it
//! ([`Reach`]: `SshSessionPool`; nothing of it is typed into a pane).

use std::sync::Arc;

use olo_pool_ui::remote::{self, Followed};
use olo_rex_client::{RexEndpoint, SshAskpass, SshSessionPool, SshTarget};

use crate::hub::RexHub;

// (How a host's pool stands, as it was last asked: the Host page's, which
// Preferences draws too.)
pub use olo_rex_panels::records::PoolStands;

pub use olo_pool_ui::remote::carried;

/// How a host is reached: its SSH connection, as the hub has it.
#[derive(Clone)]
pub struct Reach {
    pub host_instance_id: u64,
    pub ssh: Arc<SshSessionPool>,
    pub target: SshTarget,
    pub askpass: Option<Arc<dyn SshAskpass>>,
}

impl remote::Reach for Reach {
    async fn command(&self, command: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
        let ran = match input {
            Some(input) => self.ssh.put(&self.target, self.askpass.clone(), command, input).await,
            None => self.ssh.exec(&self.target, self.askpass.clone(), command, &mut |_| {}).await,
        }
        .map_err(|e| e.to_string())?;
        // (What it wrote is `Ran::output`, both its outputs as one: `put`
        // keeps nothing in `Ran::stdout`. Read from that, every action in a
        // host's window said "answered something else" of a host that had
        // done it; found by `try.py pool`.)
        Ok((ran.ok(), ran.output))
    }

    async fn follow(&self, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
        let Ok(mut out) = self.ssh.exec_stdout(&self.target, self.askpass.clone(), command).await else { return Followed::NotBegun };
        loop {
            match out.next_chunk().await {
                Ok(Some(bytes)) => {
                    if !chunk(&bytes) {
                        return Followed::Ended;
                    }
                }
                Ok(None) => return Followed::Ended,
                Err(_) => return Followed::Broke,
            }
        }
    }
}

/// The connection to host `key` and its name, if it's one reached over
/// SSH: its connection's own, or (a host not connected now, one a move
/// holds) as it would be reached.
pub fn reach(hub: &RexHub, key: &str) -> Option<(Reach, String)> {
    // A demo endpoint is a display label, never a connection target.
    if crate::server::demo_mode() {
        return None;
    }
    let (name, target, host_instance_id) = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = st.hosts.get(key).filter(|h| !h.is_local)?;
        match &h.endpoint {
            Some(RexEndpoint::Ssh { target, pool, askpass }) => {
                let reach = Reach { host_instance_id: h.host_instance_id, ssh: pool.clone(), target: target.clone(), askpass: askpass.clone() };
                return Some((reach, h.label.clone()));
            }
            _ => match crate::setup::address(&h.endpoint_raw) {
                crate::setup::Address::Ssh(target) => (h.label.clone(), target, h.host_instance_id),
                _ => return None,
            },
        }
    };
    let over = hub.over_ssh(hub.with_agent(target), None, olo_rex_client::provision::RootBy::Sudo);
    Some((Reach { host_instance_id, ssh: over.pool, target: over.target, askpass: over.askpass }, name))
}

/// How a host's pool stands, as the Host page keeps it.
fn stands(s: remote::PoolStands) -> PoolStands {
    let update_available = Some(s.behind(true));
    PoolStands { installed: s.installed, running: s.running, current: s.current, speaks: s.speaks, accounts: s.accounts, off: s.off, update_available }
}

/// What the host has of the pool, asked in one command.
pub async fn probe(reach: &Reach) -> Result<PoolStands, String> {
    remote::probe(reach).await.map(stands)
}

/// The pool's program this Olo carries put on the host and its service
/// started with it (or handed over to it, where one runs).
pub async fn install(reach: &Reach) -> Result<(), String> {
    remote::install(reach).await
}

/// The host's pool taken away (`remote::remove`).
pub async fn remove(reach: &Reach) -> Result<(), String> {
    remote::remove(reach).await
}

/// A host's pool moved to another host (`remote::move_accounts`).
pub async fn move_accounts(from: &Reach, from_name: &str, to: &Reach, to_key: &str, to_name: &str, only: Option<&[String]>) -> Result<Vec<String>, String> {
    remote::move_accounts(from, from_name, to, to_key, to_name, only).await
}

/// Host `key`'s Token Manager window opened (or brought forward).
pub fn open(hub: &Arc<RexHub>, key: &str) {
    let Some((reach, name)) = reach(hub, key) else { return };
    let (told, host, instance) = (hub.clone(), key.to_owned(), reach.host_instance_id);
    remote::open(reach, key, name, Arc::new(move |stood| told.set_pool(&host, instance, stood.map(stands))), |task| {
        hub.spawn(task);
    });
}
