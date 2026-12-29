//! A moved pane can repeat its current status before the first snapshot.
//! Preserve only the identity used to decide whether to announce it.
use super::*;
use std::sync::Weak;

pub(super) enum Previous {
    Pending(Weak<ProgramStatusRecord>),
    Confirmed(Arc<ProgramStatusRecord>),
}

impl Previous {
    pub(super) fn record(self) -> Option<Arc<ProgramStatusRecord>> {
        match self {
            Self::Pending(previous) => previous.upgrade(),
            Self::Confirmed(previous) => Some(previous),
        }
    }
}

pub(super) struct Incoming {
    control: ControlClient,
    to: String,
    tab: crate::workspace::Tab,
    records: HashMap<String, Arc<ProgramStatusRecord>>,
}

// The ordered window worker runs one transfer at a time on each host.
// Dropping the request on refusal or cancellation invalidates both weak links.
pub(super) fn begin(hub: &RexHubInner, control: &ControlClient, host: &str, to: &str, tab: &crate::workspace::Tab, old: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>) -> Option<Arc<Incoming>> {
    crate::alternate::profile()?;
    let mut records = HashMap::new();
    for (key, old) in old {
        if tab.blocks.contains(&key.block_id) {
            let pane = old.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, record)) = AgentActivity::from_records(&pane.program_statuses)
                && !record.updated_at.is_empty()
            {
                records.insert(key.block_id.clone(), Arc::new(record.clone()));
            }
        }
    }
    if records.is_empty() {
        return None;
    }
    let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let h = st.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(control)))?;
    let transfer = Arc::new(Incoming { control: control.clone(), to: to.into(), tab: tab.clone(), records });
    h.placement.incoming = Arc::downgrade(&transfer);
    Some(transfer)
}

pub(super) fn incoming(host: &HostRuntime, control: &ControlClient, session: &str) -> Option<Arc<Incoming>> {
    let transfer = host.placement.incoming.upgrade()?;
    (transfer.to == session && transfer.control.same_connection(control) && transfer.tab.present(host.sessions.get(session)?)).then_some(transfer)
}

impl Incoming {
    pub(super) fn previous(&self, pane: &str) -> Option<Previous> {
        self.records.get(pane).map(|record| Previous::Pending(Arc::downgrade(record)))
    }

    pub(super) fn confirm(&self, state: &HubState, host: &str) {
        for (block_id, record) in &self.records {
            let key = BlockKey { host_key: host.into(), session_id: self.to.clone(), block_id: block_id.clone() };
            let Some(pane) = state.blocks.get(&key) else { continue };
            let mut pane = pane.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Previous::Pending(pending)) = &pane.moved_report
                && pending.ptr_eq(&Arc::downgrade(record))
            {
                pane.moved_report = Some(Previous::Confirmed(record.clone()));
            }
        }
    }
}
