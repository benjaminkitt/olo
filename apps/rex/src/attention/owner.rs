//! Keep the control and pane that reported an event. Reconnecting data
//! can replace a terminal frame without replacing that pane's program.
use super::*;
use crate::hub::{BlockRuntime, HubState, client::Source};
use olo_sync::Mutex;
use std::sync::{Arc, Weak};

#[derive(Clone)]
pub(crate) struct Owner {
    pub source: Source,
    server: Option<String>,
    pane: Weak<Mutex<BlockRuntime>>,
    child: Option<u32>,
}

impl std::fmt::Debug for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Owner").field("host", &self.source.host).finish_non_exhaustive()
    }
}

fn program(runtime: &Arc<Mutex<BlockRuntime>>) -> Option<u32> {
    runtime.lock().unwrap_or_else(|e| e.into_inner()).process.as_ref()?.child.as_ref().map(|p| p.pid)
}

impl Owner {
    pub(crate) fn capture(state: &HubState, key: &BlockKey) -> Option<Self> {
        crate::alternate::profile()?;
        let source = Source::capture(state, &key.host_key)?;
        let server = instance(state.hosts.get(&key.host_key)?);
        let pane = state.blocks.get(key)?;
        Some(Self { source, server, pane: Arc::downgrade(pane), child: program(pane) })
    }

    fn host(&self, state: &HubState) -> bool {
        self.source.current(state) && self.server.as_ref().is_none_or(|id| instance(&state.hosts[&self.source.host]).as_ref() == Some(id))
    }

    pub(crate) fn current(&self, state: &HubState, key: &BlockKey) -> bool {
        self.source.host == key.host_key
            && self.host(state)
            && state.blocks.get(key).is_some_and(|pane| self.pane.ptr_eq(&Arc::downgrade(pane)) && self.child.zip(program(pane)).is_none_or(|(a, b)| a == b))
    }

    pub(super) fn transfer(&mut self, state: &HubState, key: &BlockKey) -> bool {
        let Some(pane) = state.blocks.get(key) else { return false };
        self.pane = Arc::downgrade(pane);
        self.current(state, key)
    }

    pub(super) fn same(&self, other: &Self) -> bool {
        self.source.control.same_connection(&other.source.control)
            && self.server.as_ref().zip(other.server.as_ref()).is_none_or(|(a, b)| a == b)
            && self.pane.ptr_eq(&other.pane)
            && self.child.zip(other.child).is_none_or(|(a, b)| a == b)
    }
}
