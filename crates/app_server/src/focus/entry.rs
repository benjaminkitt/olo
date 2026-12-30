//! Mark a stationary pointer entry on the same connection as wl_pointer.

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
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-pointer-entry-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-pointer-entry-v1.xml");
}

use protocol::olo_pointer_entry_v1::{OloPointerEntryV1, Request};

pub(crate) type Listener = std::sync::Mutex<Option<Weak<OloPointerEntryV1>>>;
struct Entry;

pub(crate) fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloPointerEntryV1, _>(1, Entry);
}

pub(crate) fn stationary(surface: &WlSurface, serial: smithay::utils::Serial) {
    let Some(client) = surface.client() else { return };
    let Some(state) = client.get_data::<ClientState>() else { return };
    let listener = state.pointer_entry.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(receiver) = listener.and_then(|l| l.upgrade().ok()) {
        receiver.stationary(surface, serial.into());
    }
}

impl<B: Backend + 'static> GlobalDispatch2<OloPointerEntryV1, AnvilState<B>> for Entry {
    fn bind(&self, _: &mut AnvilState<B>, _: &DisplayHandle, client: &Client, resource: New<OloPointerEntryV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        let bound = data_init.init(resource, Entry);
        if let Some(state) = client.get_data::<ClientState>() {
            *state.pointer_entry.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound.downgrade());
        }
    }

    fn can_view(&self, client: &Client) -> bool {
        client.get_data::<ClientState>().is_some_and(|c| !c.proxied && c.security_context.is_none())
    }
}

impl<B: Backend + 'static> Dispatch2<OloPointerEntryV1, AnvilState<B>> for Entry {
    fn request(&self, _: &mut AnvilState<B>, _: &Client, _: &OloPointerEntryV1, request: Request, _: &DisplayHandle, _: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            Request::Destroy => {}
        }
    }
}
