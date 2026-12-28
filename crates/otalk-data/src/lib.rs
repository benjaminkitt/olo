//! Local Data Kit for trusted otalk hosts. The service owns one Store and
//! serves one scoped Door per connection. The native host keeps the socket
//! outside the app sandbox. Only the service owner binds programs and grants
//! access. Calls may block and belong on a worker.

mod client;
mod provider;
pub use provider::{Column, Description, Mutation, Outcome, Provider, Stale};
mod service;
mod watch;
mod wire;

pub use client::{Cancel, Client, Watch};
pub use service::Service;
pub use watch::{Batch, Delta, Event};
pub use wire::{Capabilities, VERSION};
