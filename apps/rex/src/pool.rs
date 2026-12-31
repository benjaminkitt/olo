//! A far host's Token Manager, as Olo Rex Client shows and manages it: the
//! Token Manager app's own window of that host and everything it does there
//! (`olo_pool_ui::remote`, which Olo Agent Armada uses for its hosts
//! too), reached over the host's SSH connection as Rex has it
//! ([`Reach`]: `SshSessionPool`; nothing of it is typed into a pane).

use std::sync::Arc;

use olo_pool_ui::remote::{self, Followed};
use olo_rex_client::{RexEndpoint, SshAskpass, SshSessionPool, SshTarget};

use crate::hub::{HostOp, RexHub};

// (How a host's pool stands, as it was last asked: the Host page's, which
// Preferences draws too.)
pub use olo_rex_panels::records::PoolStands;

pub use olo_pool_ui::remote::carried;

/// How a host is reached: its SSH connection, as the hub has it.
#[derive(Clone)]
pub struct Reach {
    /// The host record from which this endpoint was read.
    pub host_instance_id: u64,
    pub ssh: Arc<SshSessionPool>,
    pub target: SshTarget,
    pub askpass: Option<Arc<dyn SshAskpass>>,
}

impl remote::Reach for Reach {
    fn window_instance(&self) -> u64 {
        self.host_instance_id
    }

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
                return Some((Reach { host_instance_id: h.host_instance_id, ssh: pool.clone(), target: target.clone(), askpass: askpass.clone() }, h.label.clone()));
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
    let release = remote::app_release();
    let unavailable = if !s.installed || s.running && s.speaks {
        None
    } else if s.newer_than(release.as_deref()) {
        Some(olo_kit::words::tr("Token Manager on this host is newer. Update Olo on this computer.").to_string())
    } else if s.link.is_none() || s.running && !carried() {
        Some(olo_kit::words::tr("This version of Olo can’t manage Token Manager on this host.").to_string())
    } else {
        None
    };
    let update_available = Some(s.running && s.link.is_some() && s.behind_for(true, release.as_deref()));
    PoolStands { installed: s.installed, running: s.running, current: s.current, speaks: s.speaks, accounts: s.accounts, off: s.off, update_available, unavailable }
}

/// What the host has of the pool, asked in one command.
pub async fn probe(reach: &impl remote::Reach) -> Result<PoolStands, String> {
    remote::probe(reach).await.map(stands)
}

/// A Host page can stay open while the service changes. Check the host
/// again for the operation the person chose.
pub async fn change(reach: &impl remote::Reach, op: HostOp) -> Result<(), String> {
    let release = remote::app_release();
    match op {
        HostOp::Install => remote::install_missing(reach).await,
        HostOp::Start => remote::start_existing(reach, release.as_deref()).await,
        HostOp::Update => remote::update_existing(reach, release.as_deref()).await,
        HostOp::Remove => remote::remove(reach).await,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replacement_host_does_not_inherit_the_previous_token_manager() {
        let hub = RexHub::test_offline(|_| {});
        let replace = || {
            let mut host = crate::hub::HostRuntime::test_connected("box", Default::default());
            host.endpoint_raw.clear();
            let instance = host.host_instance_id;
            hub.state.lock().unwrap().hosts.insert("box".into(), host);
            instance
        };
        let shown = || hub.state.lock().unwrap().host_stands("box").unwrap().pool;
        let first = replace();
        let running = Ok(PoolStands { installed: true, running: true, accounts: Some(2), ..Default::default() });
        hub.set_pool("box", first, running.clone());
        assert_eq!(shown(), Some(running.clone()));
        let next = replace();
        assert_eq!(shown(), None, "the new host showed the previous account count");
        hub.set_pool("box", first, Err("connection closed".into()));
        assert_eq!(shown(), None, "a late failure replaced the new host’s pending status");
        let missing = Ok(PoolStands::default());
        hub.set_pool("box", next, missing.clone());
        hub.set_pool("box", first, running);
        assert_eq!(shown(), Some(missing));
    }

    #[tokio::test]
    async fn the_host_page_rechecks_the_requested_pool_operation() {
        #[derive(Clone)]
        struct Host(String);
        impl remote::Reach for Host {
            async fn command(&self, command: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
                assert!(input.is_none() && command.contains("--version") && command.contains("ctl"), "an obsolete action tried to install or change the service");
                Ok((true, self.0.clone()))
            }

            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                panic!("an obsolete action tried to start or replace the service")
            }
        }

        let stopped = Host("link old\nversion olo-pool-host 2\nstopped\n".into());
        let row = probe(&stopped).await.unwrap();
        assert!(row.installed && !row.running && !row.behind(true));
        assert!(change(&stopped, HostOp::Update).await.is_err());
        assert!(change(&stopped, HostOp::Install).await.is_err());
        let newer = Host("link future\nversion olo-pool-host 99\nstopped\n".into());
        assert!(probe(&newer).await.unwrap().unavailable.is_some());
        assert!(change(&newer, HostOp::Start).await.is_err());
        assert!(change(&Host("none\n".into()), HostOp::Start).await.is_err());
        let current = Host(format!("link {}\nversion olo-pool-host 3\nstatus {{\"accounts\":[]}}\n", remote::program()));
        assert!(change(&current, HostOp::Start).await.is_err());
        assert!(change(&current, HostOp::Update).await.is_ok());
    }
}
