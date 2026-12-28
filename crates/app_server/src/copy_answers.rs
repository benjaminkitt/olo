//! `olo_copy_answers_v1` (crates/interface/protocols): says that a copy
//! app_server refuses is cancelled (smithay's data_device/device.rs does it).
//! A kit program goes by it to say whether what was copied is on the
//! clipboard, and to end after its Quit when it isn't.
//!
//! The global is offered on app_server's direct socket only: wlproxy
//! passes on only the globals it knows (wlproxy's interfaces.rs), so
//! programs from outside Olo never see it.

use smithay::{
    reexports::wayland_server::{Client, DataInit, DisplayHandle, New},
    wayland::{Dispatch2, GlobalDispatch2},
};

use crate::state::{AnvilState, Backend};

/// The protocol's server side, from its XML.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-copy-answers-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-copy-answers-v1.xml");
}

use protocol::olo_copy_answers_v1::{OloCopyAnswersV1, Request};

/// Make the global (`AnvilState::init`).
pub fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloCopyAnswersV1, _>(1, CopyAnswers);
}

/// The global's data, and a bound object's.
pub struct CopyAnswers;

impl<B: Backend + 'static> GlobalDispatch2<OloCopyAnswersV1, AnvilState<B>> for CopyAnswers {
    fn bind(&self, _: &mut AnvilState<B>, _: &DisplayHandle, _: &Client, resource: New<OloCopyAnswersV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        data_init.init(resource, CopyAnswers);
    }
}

impl<B: Backend + 'static> Dispatch2<OloCopyAnswersV1, AnvilState<B>> for CopyAnswers {
    fn request(&self, _: &mut AnvilState<B>, _: &Client, _: &OloCopyAnswersV1, request: Request, _: &DisplayHandle, _: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            Request::Destroy => {}
        }
    }
}
