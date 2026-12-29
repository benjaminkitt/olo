//! Follow this process only while someone has requested an update review.
//! A running shell can stay attached after its window leaves the screen.

use super::*;
use olo_protocol::{Client, Event, EventKind, Reply, Request, WindowInfo};
use std::{net::Shutdown, os::unix::net::UnixStream};
use tokio::sync::watch;

pub(super) struct Visibility {
    pub(super) hidden: watch::Receiver<bool>,
    stop: Option<UnixStream>,
}

impl Drop for Visibility {
    fn drop(&mut self) {
        if let Some(stream) = &self.stop {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

fn all_hidden(windows: &[WindowInfo], pid: i32) -> bool {
    // ListWindows includes frames only on a visible workspace, on any
    // display. An empty list during a reload cannot establish visibility.
    let mut ours = windows.iter().filter(|w| w.pid == Some(pid)).peekable();
    ours.peek().is_some() && ours.all(|w| !w.unplaced && (w.minimized || w.behind || w.frame.is_none()))
}

fn hidden_now() -> Result<bool, String> {
    let mut client = Client::connect_until(Instant::now() + Duration::from_secs(3)).map_err(|e| e.to_string())?;
    let Reply::Windows { windows } = client.request(&Request::ListWindows).map_err(|e| e.to_string())? else {
        return Err("Couldn’t identify the Rex windows.".into());
    };
    Ok(all_hidden(&windows, std::process::id() as i32))
}

impl Desktop {
    pub(super) fn hidden(&self) -> Result<bool, String> {
        match self {
            Desktop::Olo => hidden_now(),
            #[cfg(test)]
            Desktop::Private(supervisor) => Ok(*supervisor.hidden.borrow()),
        }
    }

    pub(super) fn observe(&self) -> Result<Visibility, String> {
        #[cfg(test)]
        if let Desktop::Private(supervisor) = self {
            let hidden = supervisor.hidden.subscribe();
            supervisor.waiting.notify_one();
            return Ok(Visibility { hidden, stop: None });
        }
        // Subscribe before taking the snapshot so a hide during setup
        // cannot leave the review waiting for another window change.
        let mut client = Client::connect_until(Instant::now() + Duration::from_secs(3)).map_err(|e| e.to_string())?;
        client.subscribe_to(&[EventKind::Workspace, EventKind::OwnWindows]).map_err(|e| e.to_string())?;
        client.clear_deadline().map_err(|e| e.to_string())?;
        let stop = client.closer().map_err(|e| e.to_string())?;
        let (send, hidden) = watch::channel(hidden_now()?);
        tokio::task::spawn_blocking(move || {
            for event in client.into_subscribed_events() {
                match event {
                    Ok(Event::WindowsChanged { .. } | Event::WorkspaceChanged { .. }) => {
                        let Ok(next) = hidden_now() else { break };
                        send.send_if_modified(|old| std::mem::replace(old, next) != next);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Visibility { hidden, stop: Some(stop) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_counts_our_other_windows_on_every_display_and_waits_for_placement() {
        let window = |id: u64, pid: i32| -> WindowInfo {
            serde_json::from_value(json!({
                "id": id, "pid":pid, "app_id":"client", "title":"Rex",
                "workspace":1, "minimized":false, "focused":false,
                "frame":{"x":1800,"y":10,"width":640,"height":480}
            }))
            .unwrap()
        };
        let mut windows = vec![window(1, 1)];
        assert!(!all_hidden(&windows, 2));
        windows.push(window(2, 2));
        windows[1].minimized = true;
        assert!(all_hidden(&windows, 2));
        windows.push(window(3, 2));
        assert!(!all_hidden(&windows, 2));
        windows[2].behind = true;
        assert!(all_hidden(&windows, 2));
        windows[2].behind = false;
        windows[2].frame = None;
        assert!(all_hidden(&windows, 2));
        windows[2].unplaced = true;
        assert!(!all_hidden(&windows, 2));
    }
}
