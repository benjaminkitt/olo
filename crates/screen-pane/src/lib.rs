//! Shared Agent Screen pane, source abstraction, and screen backends.
//!
//! Embedded by `apps/screen` (Agent Screens) and designed for `apps/rex`
//! (Rex's Activity sidebar) as its second caller so every local and remote Rex
//! host screen shares one Live / History / Stats / Passwords UI.

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod test_wait {
    use std::sync::mpsc;

    pub const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    /// Bound the whole call, including a blocked accept or a worker join.
    /// A panic disconnects the channel and comes back through join.
    pub fn guarded<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let value = call();
            let _ = tx.send(());
            value
        });
        assert_ne!(rx.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Timeout), "screen call hung");
        worker.join().unwrap()
    }

    /// Leave the connection in the listen queue until the caller returns.
    /// Reading the request to EOF proves the client gave up without a reply.
    pub fn silent(listener: std::os::unix::net::UnixListener, expected: olo_protocol::Request, call: impl FnOnce() + Send + 'static) {
        guarded(move || {
            call();
            listener.set_nonblocking(true).unwrap();
            let (peer, _) = listener.accept().expect("no compositor request");
            assert_eq!(serde_json::from_reader::<_, olo_protocol::Request>(peer).unwrap(), expected);
        });
    }
}

mod clip;
pub mod export;
pub mod history;
pub mod local;
pub mod moving;
pub mod pane;
pub mod paths;
mod picture;
pub mod record;
mod replay;
pub mod rex_client;
pub mod rex_sock;
pub mod screens;
pub mod shares;
pub mod source;
mod stats;
pub mod stream;

pub use local::LocalScreenSource;
pub use olo_screen_codec::{EncodedDelta, Frame, FrameIndex, FrameMark, TileEncoding, TileRect};
pub use pane::{
    HEADER_H, ResolvedControlShortcut, ScreenMenuState, ScreenPane, ScreenPaneEvent, Tab, capture_stop_expectations, capture_stop_expectations_strict, control_shortcuts, control_shortcuts_detailed,
    fit_scale_in, header_bar, is_control_shortcut, is_control_shortcut_with_command,
};
pub use picture::Shot;
pub use rex_client::{OpenHostError, RexSockClient, RexSockOpener};
pub use shares::Padded;
pub use source::{
    ExportCancel, HistoryEvent, HistoryHandle, LiveEvent, LiveHandle, LiveStatus, NoopHandle, PaneCapabilities, PasswordsMode, Refusal, Remedy, ScreenId, ScreenInfo, ScreenLocation, ScreenSource, ScreenState,
};
pub use stream::{CommandOutput, HostCapabilities, HostProtocolCache, LiveStream, ReconnectPolicy, StreamOpener, StreamScreenSource};
