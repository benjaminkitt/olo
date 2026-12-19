//! `olo_close_group_v1` (crates/interface/protocols): Deskbar's Close All
//! passes its windows as one act (`Request::CloseAll`). The windows are
//! sorted by the Wayland client that shows them, in the order the act
//! named them. A client that bound the global gets its windows of the act
//! as one request: a `window` event for each, then `close`. Any other
//! client gets `xdg_toplevel.close` for each window, as `Request::Close`
//! gives it, so a program from before the protocol, or one from outside
//! Olo, closes them as it always has. A close of one window never comes
//! here, and nothing puts separate closes together.
//!
//! The global is offered on app_server's direct socket only: wlproxy
//! passes on only the globals it knows (wlproxy's interfaces.rs), so
//! programs from outside Olo never see it.

use smithay::reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource, backend::ClientId};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use tracing::info;

use crate::{
    shell::WindowElement,
    state::{AnvilState, Backend},
};

/// The protocol's server side, from its XML.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-close-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-close-group-v1.xml");
}

use protocol::olo_close_group_manager_v1::{self as manager, OloCloseGroupManagerV1};

/// Make the global (`AnvilState::init`).
pub fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloCloseGroupManagerV1, _>(1, CloseGroupGlobal);
}

/// The global's data.
pub struct CloseGroupGlobal;
/// A bound manager's.
pub struct CloseGroupManager;

/// The managers clients hold, on `AnvilState`, in the order they were
/// bound.
#[derive(Debug, Default)]
pub struct CloseGroups {
    managers: Vec<OloCloseGroupManagerV1>,
}

impl CloseGroups {
    /// The manager a client's requests go to: the first it bound and
    /// still holds.
    fn of(&self, client: &ClientId) -> Option<&OloCloseGroupManagerV1> {
        self.managers.iter().find(|m| m.is_alive() && m.client().is_some_and(|c| c.id() == *client))
    }
}

impl<B: Backend> AnvilState<B> {
    /// `Request::CloseAll`: `windows`, in the act's order, each client's
    /// as one request where it takes one, else closed one by one.
    pub fn close_together(&mut self, windows: &[WindowElement], by: &str) {
        let mut each: Vec<(Option<ClientId>, Vec<&WindowElement>)> = Vec::new();
        for w in windows {
            let client = w.wl_surface().and_then(|s| s.client()).map(|c| c.id());
            match each.iter_mut().find(|(c, _)| client.is_some() && *c == client) {
                Some((_, theirs)) => theirs.push(w),
                None => each.push((client, vec![w])),
            }
        }
        for (client, theirs) in each {
            let manager = client.as_ref().and_then(|c| self.close_groups.of(c)).cloned();
            info!(windows = ?theirs.iter().map(|w| w.id()).collect::<Vec<_>>(), app_id = theirs[0].app_id(), together = manager.is_some(), by, "asked to close windows as one act");
            let Some(manager) = manager else {
                for w in theirs {
                    self.close_window(w);
                }
                continue;
            };
            for w in theirs {
                // (As `close_window` marks a window asked to close.)
                w.meta().close_asked.set(Some(std::time::Instant::now()));
                if let Some(surface) = w.wl_surface() {
                    manager.window(&surface);
                }
            }
            manager.close();
        }
    }
}

impl<B: Backend + 'static> GlobalDispatch2<OloCloseGroupManagerV1, AnvilState<B>> for CloseGroupGlobal {
    fn bind(&self, state: &mut AnvilState<B>, _dh: &DisplayHandle, _client: &Client, resource: New<OloCloseGroupManagerV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        let manager = data_init.init(resource, CloseGroupManager);
        state.close_groups.managers.push(manager);
    }
}

impl<B: Backend + 'static> Dispatch2<OloCloseGroupManagerV1, AnvilState<B>> for CloseGroupManager {
    fn request(&self, _state: &mut AnvilState<B>, _client: &Client, _resource: &OloCloseGroupManagerV1, request: manager::Request, _dh: &DisplayHandle, _data_init: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            manager::Request::Destroy => {}
        }
    }

    fn destroyed(&self, state: &mut AnvilState<B>, _client: ClientId, resource: &OloCloseGroupManagerV1) {
        let gone = resource.id();
        state.close_groups.managers.retain(|m| m.id() != gone && m.is_alive());
    }
}
