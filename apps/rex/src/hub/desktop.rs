//! What a client tells every host about the desktop it is on. A host can
//! have more than one client of a desktop attached: Olo Rex Client, one of
//! another OTalk profile, and a personal app with Rex in it. They name the
//! same desktop here, so the host asks one of them for what an `olo` command
//! needs. It prefers the one that serves the names the desktop's programs
//! look for, and that client says so here. `olo_rex_link::desktop` is how a
//! host reads this.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use olo_rex_client::{ControlClient, KeymapAction};
use olo_rex_link::desktop::{ENTRY, words};

use super::{HubNotice, RexHub, RexHubInner};
use crate::keymap;

/// The Unix time at which this client began to serve. 0 while it doesn't.
static SERVING: AtomicU64 = AtomicU64::new(0);

pub(super) fn serving() -> u64 {
    SERVING.load(Ordering::SeqCst)
}

/// Names this desktop for the hosts it connects to. Every client here gives
/// the same name, whatever its program, profile and folders are.
///
/// The fixed context keeps the name to this one use, as an application's ID
/// does in systemd's application-specific machine ID: nobody can match it
/// with what this computer is called elsewhere. The boot ID can't be
/// guessed, and it tells apart two computers made from one disk image, which
/// share a machine ID. The machine ID tells apart two containers on one
/// kernel. Each user is a desktop of their own, and so is each display (an
/// Agent Screen has its own).
fn identity() -> Option<String> {
    let id = |path: &str| std::fs::read_to_string(path).ok().map(|id| id.trim().to_owned());
    let boot = id("/proc/sys/kernel/random/boot_id").filter(|id| !id.is_empty())?;
    let machine = id("/etc/machine-id").unwrap_or_default();
    // SAFETY: getuid can't fail.
    let user = unsafe { libc::getuid() };
    let desktop = format!("{machine}\n{boot}\n{user}\n{}", olo_xdg::display_name());
    Some(olo_rex_client::quic::hex(&blake3::derive_key("Olo Rex desktop of a client v1", desktop.as_bytes())[..16]))
}

/// What this client declares to a host: its commands, and the entry that
/// says which desktop it is of and whether it serves it.
pub(crate) fn declared(revision: u32) -> Vec<KeymapAction> {
    let mut actions = keymap::register_actions_for(revision);
    actions.extend(identity().map(|desktop| KeymapAction {
        name: ENTRY.into(),
        kind: Some("client".into()),
        source: Some("olo-rex".into()),
        keywords: Some(words(&desktop, serving())),
        no_palette: revision >= 75,
        ..Default::default()
    }));
    actions
}

impl RexHub {
    /// Says whether this client serves the desktop's shared names (the
    /// files, manage and screens sockets). A host that has more than one of
    /// the desktop's clients attached asks the one that does.
    ///
    /// Any thread can call this, also outside a runtime and before a host is
    /// connected, but not while it holds the hub's state. It doesn't wait
    /// for a host. Each connected one is told on the hub's runtime, and one
    /// that is being connected to as soon as it is.
    pub fn serve_desktop(&self, serving: bool) {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(1, |t| t.as_secs().max(1));
        let changed = if serving { SERVING.compare_exchange(0, now, Ordering::SeqCst, Ordering::SeqCst).is_ok() } else { SERVING.swap(0, Ordering::SeqCst) != 0 };
        if !changed {
            return;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (host, h) in &st.hosts {
            if let Some(ctrl) = &h.control {
                self.inner.declare_soon(host, ctrl);
            }
        }
    }
}

impl RexHubInner {
    /// Declares this client to the host again, and keeps the shortcuts that
    /// hold there now.
    pub(super) async fn declare(&self, host_key: &str, ctrl: &ControlClient) {
        let overrides = keymap::overrides(host_key, &self.state.lock().unwrap_or_else(|e| e.into_inner()).settings.keymap_overrides);
        let actions = declared(ctrl.api_revision());
        let Ok((keymap, desktop)) = keymap::negotiate(ctrl, host_key, &actions, &overrides).await else { return };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = st.hosts.get_mut(host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
        // (Two of these can be on their way at once. An answer from before
        // the host's configuration changed can't replace a later one.)
        if h.keymap_config.as_ref().is_some_and(|c| c.generation > keymap.config.generation) {
            return;
        }
        h.desktop_keys = desktop;
        h.keymap_bindings = keymap.bindings;
        h.keymap_modes = keymap.modes.unwrap_or_default();
        h.keymap_diagnostics = keymap.diagnostics;
        h.keymap_actions = keymap.actions.unwrap_or_default();
        h.keymap_config = Some(keymap.config);
        drop(st);
        (self.notify)(HubNotice::StateChanged);
    }

    /// [`Self::declare`] on the hub's runtime, for a caller that can't wait.
    pub(super) fn declare_soon(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient) {
        let (inner, host_key, ctrl) = (self.clone(), host_key.to_owned(), ctrl.clone());
        self.rt_handle.spawn(async move { inner.declare(&host_key, &ctrl).await });
    }
}
