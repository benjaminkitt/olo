//! Olo: the client side of olo-close-group-v1 (`protocols/`). Deskbar's
//! Close All gives the program its own windows of the act as one request
//! (`on_close_all_requested`). Binding the global is what tells
//! app_server the program takes one; without it, each window gets a
//! close of its own.

use wayland_client::{Connection, Dispatch, QueueHandle};

use super::client::WaylandClientStatePtr;

/// Olo's own protocol, as wayland-scanner makes it.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub(crate) mod protocol {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-close-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-close-group-v1.xml");
}

use protocol::olo_close_group_manager_v1::Event;
pub(crate) use protocol::olo_close_group_manager_v1::OloCloseGroupManagerV1;

impl Dispatch<OloCloseGroupManagerV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &OloCloseGroupManagerV1, event: Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            Event::Window { surface } => this.close_group_window(&surface),
            Event::Close => this.close_group_close(),
        }
    }
}
