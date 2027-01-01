//! Execute a checked otalk program on a window worker or in an isolated check.
//! The host owns the data and permissions. A render produces a description for the Olo kit.
//!
//! Use [`Runtime::configured`] to supply a clock, seed, time zone and [`Host`]
//! before initializers run. Call [`Runtime::open`] for a new window, or
//! [`Runtime::restore_window`] with its previous [`Runtime::window_state`].
//! A successful [`Runtime::render`] issues callback IDs for that view. Resolve
//! the stable control key in the current view before calling [`Runtime::invoke`].
//! Sleep until [`Runtime::next_wake`] or a new event. Pass elapsed milliseconds
//! to [`Runtime::advance`] on the worker.
//!
//! Keep one runtime per window. Run received source in an `otalk-sandbox`
//! child. Checks require a disposable [`Host::isolated`] adapter and a fresh
//! runtime per check. Only a failed assertion sets [`Stop::expected`].

#![forbid(unsafe_code)]

mod checks;
mod csv;
mod host;
mod html;
mod json;
mod layers;
mod native;
mod rng;
mod runtime;
mod source;
mod tasks;
mod text;
mod theme;
mod time;
mod tone;
mod value;
mod view;
mod vm;
mod window;

pub use checks::{InputAction, InputDraft, InputFocus};
pub use host::{Cause, DesktopRequest, Edit, Effect, Files, Host, Query, Thing};
pub use runtime::{Runtime, WindowContext, WindowDisplay, WindowFrame, WindowMigration};
pub use tasks::{TaskTiming, TaskTimings};
pub use text::parse_int_words;
pub use theme::theme_colors;
pub use tone::{MAX_TONES, Tone};
pub use view::{Node, View, rows::RowViewports};
pub use vm::{Limits, Stop};
pub use window::{WindowReads, WindowStart};

/// Format of a private window snapshot, including saved declaration types.
pub const WINDOW_FORMAT: u32 = 1;
