//! A client sets only its own toplevel's frame accent. The Wayland
//! object argument resolves in the caller's connection. No numeric
//! window id or application name can select another client's frame.

use smithay::{
    reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource},
    wayland::{Dispatch2, GlobalDispatch2},
};

use crate::state::{AnvilState, Backend, direct_client};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-window-style-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-window-style-v1.xml");
}

use protocol::olo_window_style_v1::{OloWindowStyleV1, Request};

struct WindowStyle;

pub(crate) fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloWindowStyleV1, _>(1, WindowStyle);
}

impl<B: Backend + 'static> GlobalDispatch2<OloWindowStyleV1, AnvilState<B>> for WindowStyle {
    fn bind(&self, _: &mut AnvilState<B>, _: &DisplayHandle, _: &Client, resource: New<OloWindowStyleV1>, init: &mut DataInit<'_, AnvilState<B>>) {
        init.init(resource, WindowStyle);
    }

    fn can_view(&self, client: &Client) -> bool {
        use std::sync::atomic::Ordering;
        direct_client(client).is_some_and(|state| state.ours.load(Ordering::Relaxed) || state.otalk.load(Ordering::Relaxed))
    }
}

impl<B: Backend + 'static> Dispatch2<OloWindowStyleV1, AnvilState<B>> for WindowStyle {
    fn request(&self, state: &mut AnvilState<B>, client: &Client, _: &OloWindowStyleV1, request: Request, _: &DisplayHandle, _: &mut DataInit<'_, AnvilState<B>>) {
        let (surface, color) = match request {
            Request::SetActiveBorder { surface, rgb } => {
                let [_, r, g, b] = rgb.to_be_bytes();
                (surface, Some([r, g, b]))
            }
            Request::ResetActiveBorder { surface } => (surface, None),
            Request::Destroy => return,
        };
        if surface.client().is_some_and(|owner| owner.id() == client.id())
            && let Some(window) = state.registered_toplevel(&surface)
        {
            window.decoration().active_border = color;
        }
    }
}
