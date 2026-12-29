//! A toplevel's active frame colour. The display thread sends only
//! changes. Older servers omit this global and draw their usual frames.

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-window-style-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-window-style-v1.xml");
}

pub(crate) use protocol::olo_window_style_v1::OloWindowStyleV1;
