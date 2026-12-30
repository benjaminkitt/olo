//! Tell the window about a desktop shortcut between two of its own
//! keys. This goes on the same Wayland connection as the keys.

use smithay::{
    reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource, Weak, protocol::wl_surface::WlSurface},
    wayland::{Dispatch2, GlobalDispatch2},
};

use crate::state::{AnvilState, Backend, ClientState};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-key-cancel-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-key-cancel-v1.xml");
}

use protocol::olo_key_cancel_v1::{OloKeyCancelV1, Request};

pub(crate) type Listener = std::sync::Mutex<Option<Weak<OloKeyCancelV1>>>;
struct Cancel;

pub(crate) fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloKeyCancelV1, _>(2, Cancel);
}

fn listener(surface: &WlSurface) -> Option<OloKeyCancelV1> {
    let client = surface.client()?;
    let state = client.get_data::<ClientState>()?;
    let listener = state.key_cancel.lock().unwrap_or_else(|e| e.into_inner()).clone();
    listener?.upgrade().ok()
}

pub(crate) fn terminal_command(surface: &WlSurface, serial: u32, key: u32, held: olo_protocol::Chord) {
    if let Some(receiver) = listener(surface).filter(|receiver| receiver.version() >= 2) {
        receiver.terminal_command(surface, serial, key, held.ctrl.into(), held.shift.into());
    }
}

pub(crate) fn send(surface: &WlSurface) {
    if let Some(receiver) = listener(surface) {
        receiver.cancelled(surface);
    }
}

impl<B: Backend + 'static> GlobalDispatch2<OloKeyCancelV1, AnvilState<B>> for Cancel {
    fn bind(&self, _: &mut AnvilState<B>, _: &DisplayHandle, client: &Client, resource: New<OloKeyCancelV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        let bound = data_init.init(resource, Cancel);
        if let Some(state) = client.get_data::<ClientState>() {
            *state.key_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound.downgrade());
        }
    }

    fn can_view(&self, client: &Client) -> bool {
        client.get_data::<ClientState>().is_some_and(|c| !c.proxied && c.security_context.is_none())
    }
}

impl<B: Backend + 'static> Dispatch2<OloKeyCancelV1, AnvilState<B>> for Cancel {
    fn request(&self, _: &mut AnvilState<B>, _: &Client, _: &OloKeyCancelV1, request: Request, _: &DisplayHandle, _: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            Request::Destroy => {}
        }
    }
}
