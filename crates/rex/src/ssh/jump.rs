//! Resolve aliases before opening the first socket. Each jump gets a
//! separate host-key check and login. Its only channel leads to the next
//! named SSH endpoint. The destination alone gets the Rex agent grant.

use super::{KeyCell, PeerCell, PinnedEndpoint, PooledHandle, ResolvedSshConfig, RexError, SshAskpass, SshTarget, authenticate_one, resolve_ssh_config};
use std::{collections::HashSet, sync::Arc};

const MAX_JUMPS: usize = 8;

fn chain(target: &SshTarget, destination: &ResolvedSshConfig) -> Result<Vec<(SshTarget, ResolvedSshConfig)>, RexError> {
    fn add(target: &SshTarget, jumps: &[String], seen: &mut HashSet<String>, result: &mut Vec<(SshTarget, ResolvedSshConfig)>) -> Result<(), RexError> {
        for raw in jumps {
            if raw.contains(['/', '?', '#', '\\']) || raw.rsplit_once('@').is_some_and(|(user, _)| user.contains(['@', ':'])) {
                return Err(RexError::Ssh("Expected [user@]host[:port] in ProxyJump.".into()));
            }
            let mut hop = SshTarget::parse(raw)?;
            if seen.len() > MAX_JUMPS || !seen.insert(hop.host.to_ascii_lowercase()) {
                return Err(RexError::Ssh("ProxyJump contains a loop or more than eight hosts.".into()));
            }
            hop.config_file = target.config_file.clone();
            hop.allow_proxy_jump = true;
            hop.keys_only = target.keys_only;
            hop.agent_socket = target.agent_socket.clone();
            let resolved = resolve_ssh_config(&hop)?;
            if !result.is_empty() && (resolved.proxy_command.is_some() || !resolved.jumps.is_empty()) {
                return Err(RexError::Ssh("A later ProxyJump host specifies a conflicting route.".into()));
            }
            add(target, &resolved.jumps, seen, result)?;
            result.push((hop, resolved));
        }
        Ok(())
    }
    let mut seen = HashSet::from([target.host.to_ascii_lowercase()]);
    let mut result = Vec::new();
    add(target, &destination.jumps, &mut seen, &mut result)?;
    Ok(result)
}

pub(super) async fn open(target: &SshTarget, destination: &ResolvedSshConfig, askpass: Option<Arc<dyn SshAskpass>>, generation: u64) -> Result<Option<Arc<PooledHandle>>, RexError> {
    if destination.jumps.is_empty() {
        return Ok(None);
    }
    let mut via = None;
    for (hop, resolved) in chain(target, destination)? {
        let pinned = PinnedEndpoint { resolved, peer_addr: None, verified_key: None, generation, via };
        let handle = authenticate_one(&hop, askpass.clone(), Default::default(), pinned, PeerCell::default(), KeyCell::default(), super::PromptMode::Manual).await?;
        via = Some(Arc::new(handle));
    }
    Ok(via)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_jump_resolves_aliases_and_preserves_host_separation() {
        let scratch = crate::script_dir();
        let config = scratch.path().join("config");
        let mut target = SshTarget::parse("root@work").unwrap();
        target.keys_only = true;
        target.config_file = Some(config.clone());
        target.agent_socket = Some(scratch.path().join("agent"));
        std::fs::write(&config, "Host work\n ProxyJump alice@gate:2200,bob@relay\nHost gate\n HostName gateway.test\n Port 22\nHost relay\n Port 2222\n").unwrap();
        assert!(resolve_ssh_config(&target).is_err());
        target.allow_proxy_jump = true;
        let hops = chain(&target, &resolve_ssh_config(&target).unwrap()).unwrap();
        assert_eq!(hops.len(), 2);
        let (hop, first) = &hops[0];
        assert_eq!((first.hostname.as_str(), first.port, first.user.as_str()), ("gateway.test", 2200, "alice"));
        assert!(hop.keys_only && hop.agent_socket == target.agent_socket);
        assert_eq!((hops[1].1.hostname.as_str(), hops[1].1.port, hops[1].1.user.as_str()), ("relay", 2222, "bob"));
        std::fs::write(&config, "Host work\n ProxyJump relay\nHost relay\n ProxyJump work\n").unwrap();
        assert!(chain(&target, &resolve_ssh_config(&target).unwrap()).is_err());
    }
}
