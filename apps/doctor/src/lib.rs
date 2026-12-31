//! Olo Doctor: the checks and the suggestions (once Olo Suggestions, an
//! app of its own), the steps that fix or apply them, the privileged
//! helper, the session's watch, and the window and command line (`run`).

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
#[path = "../../../tools/dev/test_pid.rs"]
mod test_pid;

mod app;
pub mod applied;
pub mod checks;
pub mod crashes;
pub mod demo;
pub mod distro;
#[path = "../../wifi-heal/src/driver.rs"]
pub mod driver;
pub mod fans;
pub mod fix;
pub mod helper;
pub mod ignored;
pub mod kept_core;
pub mod kernel;
pub mod login_screen;
pub mod needs;
pub mod network;
pub mod network_arp;
pub mod notify;
pub mod port;
pub mod pqc;
pub mod pqc_wizard;
pub mod releases;
pub mod remote_desktop;
pub mod scheduler;
pub mod suggest;

pub use app::run;
