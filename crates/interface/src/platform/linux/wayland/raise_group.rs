//! Olo: the client side of olo-raise-group-v1 (`protocols/`). The
//! program's windows raised as one act (`crate::RaiseGroup`): a group is
//! made for the act at its first window, each window is added at its
//! place (a new one before its xdg_surface is made, so it opens behind
//! unless it is the first), and once every place is taken or given up
//! the group is done and let go (`WaylandClientState::raise_group_settle`).
//! Nothing comes back from app_server.

/// Olo's own protocol, as wayland-scanner makes it.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub(crate) mod protocol {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-raise-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-raise-group-v1.xml");
}

pub(crate) use protocol::{olo_raise_group_manager_v1::OloRaiseGroupManagerV1, olo_raise_group_v1::OloRaiseGroupV1};

// (Neither has events: `delegate_noop!` in client.rs.)
