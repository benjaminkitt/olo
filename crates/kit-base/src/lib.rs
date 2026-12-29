//! What Olo's kits share that doesn't draw: one process per app
//! (`instance`), the desktop's settings, notifications, files and
//! places, watching folders, Tracker, the spacing system (`metrics`),
//! and the socket agents and the command palette read apps through
//! (`commands`), with what the layout review finds (`review`), a list's
//! selection (`list`) and the keyboard profile's keys (`keys`).

#[cfg(test)]
extern crate self as olo_kit;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

pub mod airplay;
pub mod app_names;
#[cfg(target_os = "linux")]
pub mod clipboard;
#[cfg(not(target_os = "linux"))]
#[path = "clipboard_nonlinux.rs"]
pub mod clipboard;
mod clipboard_files;
pub mod clock;
pub mod commands;
pub mod files;
pub mod gpu;
pub mod instance;
pub mod keys;
pub mod layout_review;
pub mod list;
pub mod masonry;
pub mod metrics;
pub mod moving;
pub mod names;
#[cfg(target_os = "linux")]
pub mod notify;
#[cfg(not(target_os = "linux"))]
#[path = "notify_nonlinux.rs"]
pub mod notify;
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code)]
mod notify_nonlinux;
pub mod numbers;
pub mod places;
#[cfg(target_os = "linux")]
pub mod promise;
pub mod remote_desktop;
pub mod restore;
pub mod review;
pub mod search;
pub mod settings;
pub mod spell;
pub mod store;
pub mod tracker;
/// Following files and folders: a crate of its own (`olo-watch`), so what
/// isn't a kit app (the Armada daemon) follows folders the same way.
pub use olo_watch as watch;
pub mod words;
pub mod workspaces;

use std::{any::Any, sync::Arc};

pub use olo_xdg::{apps, config_dir, exec_self, find_program, open};

/// Send messages to the app (`App::message`) from any thread.
#[derive(Clone)]
pub struct Proxy {
    send: Arc<dyn Fn(Box<dyn Any + Send>) + Send + Sync>,
}

impl Proxy {
    /// A proxy that hands each message to `send` (which gets it to the
    /// app's thread).
    pub fn new(send: impl Fn(Box<dyn Any + Send>) + Send + Sync + 'static) -> Proxy {
        Proxy { send: Arc::new(send) }
    }

    pub fn send<T: Any + Send>(&self, message: T) {
        (self.send)(Box::new(message));
    }
}
