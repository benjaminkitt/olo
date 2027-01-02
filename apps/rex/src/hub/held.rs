//! A host that a move has stopped ([`crate::moving`]). Connecting to it
//! would start its Rex server again, so its loop waits here until the move is
//! over. Every client of this account does, not only the one that makes the
//! move, and the host's state says why.

use std::sync::Arc;

use tokio::sync::Notify;

use super::{HostConnState, HubNotice, LET_GO, RexHubInner};
use crate::{moving, screens_sock};

/// What a host's loop does after [`RexHubInner::until_moved`].
pub(super) enum Next {
    Connect,
    /// Connects, and doesn't wait for this move again: the person asked for
    /// the host all the same.
    Asked,
    End,
}

impl RexHubInner {
    /// Waits for as long as a move has the host stopped. After an undo the
    /// host is connected to again. After a move that went through, the
    /// account is on the other host, and this one stays let go of.
    pub(super) async fn until_moved(&self, key: &str, retry: &Arc<Notify>) -> Next {
        let Some(held) = moving::held(key) else { return Next::Connect };
        let why = olo_kit::tr!("It is being moved to {}.", held.to).to_string();
        // (If the client that makes the move ends before the move does, this
        // one shows it.)
        tokio::task::spawn_blocking(moving::show_interrupted);
        let over = moving::released(key);
        tokio::pin!(over);
        loop {
            // (Let go of meanwhile: of all that can wake this loop, only the
            // person's own Connect takes it off that list.)
            if !self.held_state(key, retry, HostConnState::Reconnecting { attempt: 1, last_error: why.clone() }, true) {
                return Next::End;
            }
            let next = tokio::select! {
                biased;
                undone = &mut over => if undone { Next::Connect } else { Next::End },
                () = retry.notified() => {
                    let asked = !LET_GO.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|k| k == key);
                    // (An undo can fail for good, when the other host is
                    // gone. The person still gets at this one.)
                    if !asked || moving::at_work(key) {
                        continue;
                    }
                    Next::Asked
                }
            };
            let connects = !matches!(next, Next::End);
            let state = if connects { HostConnState::Connecting } else { HostConnState::Disconnected };
            return if self.held_state(key, retry, state, !connects) { next } else { Next::End };
        }
    }

    /// Puts the host in `state` and on or off the list of those let go of.
    /// False if its loop isn't the host's any more.
    fn held_state(&self, key: &str, retry: &Arc<Notify>, state: HostConnState, let_go: bool) -> bool {
        let (instance, seq, screens) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = st.hosts.get_mut(key).filter(|h| h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, retry))) else { return false };
            if state == HostConnState::Disconnected {
                (h.retry, h.connection_lost) = (None, None);
            }
            h.conn_state = state;
            h.screens_state_seq += 1;
            let mut list = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|k| k != key);
            if let_go {
                list.push(key.to_owned());
            }
            (h.host_instance_id, h.screens_state_seq, screens_sock::is_ssh_endpoint(&h.endpoint_raw).then(|| screens_sock::conn_state_to_rex(&h.conn_state)))
        };
        if let Some((state, why)) = screens {
            self.screens_service.host_state_changed(key, instance, None, seq, state, why, None);
        }
        (self.notify)(HubNotice::StateChanged);
        true
    }
}
