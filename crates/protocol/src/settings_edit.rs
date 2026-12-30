//! A settings edit is the difference between two typed snapshots. The
//! client sends no field paths. Only a field that Settings writes can
//! change, and the result must still be readable as Settings.

use serde_json::Value;

use crate::{Client, ClientError, Reply, Request, Settings};

/// Limit the two snapshots together, including the request envelope.
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const CHANGED: &str = "Changed elsewhere while you were editing.";

impl Client {
    /// A server that predates EditSettings rejected the request before
    /// acting on it. Read again on the same connection before sending
    /// the older request. Only a new server can make both steps atomic.
    pub(super) fn edit_older_server(&mut self, before: &Settings, next: &Settings) -> Result<Reply, ClientError> {
        let Reply::Settings { settings } = self.request(&Request::GetSettings)? else {
            return Err(ClientError::Server("Not applied.".into()));
        };
        match settings.with_edit(before, next).map_err(|e| ClientError::Server(e.into()))? {
            Some(settings) => self.request(&Request::SetSettings { settings }),
            None => Ok(Reply::Ok),
        }
    }
}

impl Settings {
    /// Reapply the change from `before` to `next` to the current settings.
    /// None means the caller has nothing to save. Disjoint object fields
    /// compose. Lists have no common row identity and change as a whole.
    pub fn with_edit(&self, before: &Self, next: &Self) -> Result<Option<Self>, &'static str> {
        if before == next || self == next {
            return Ok(None);
        }
        if self == before {
            return Ok(Some(next.clone()));
        }
        let value = |s: &Self| serde_json::to_value(s).map_err(|_| "Not applied.");
        let mut current = value(self)?;
        if !merge(&mut current, &value(before)?, &value(next)?)? {
            return Ok(None);
        }
        serde_json::from_value(current).map(Some).map_err(|_| "Not applied.")
    }
}

fn merge(current: &mut Value, before: &Value, next: &Value) -> Result<bool, &'static str> {
    if before == next || current == next {
        return Ok(false);
    }
    if current == before {
        current.clone_from(next);
        return Ok(true);
    }
    let (Value::Object(current), Value::Object(before), Value::Object(next)) = (current, before, next) else {
        return Err(CHANGED);
    };
    let mut changed = false;
    for (key, old) in before {
        match (current.get_mut(key), next.get(key)) {
            (_, Some(new)) if new == old => {}
            (Some(now), Some(new)) => changed |= merge(now, old, new)?,
            (None, None) => {}
            (Some(now), None) if now == old => {
                current.remove(key);
                changed = true;
            }
            _ => return Err(CHANGED),
        }
    }
    for (key, added) in next {
        if !before.contains_key(key) {
            match current.get_mut(key) {
                Some(now) if now == added => {}
                // Two apps can choose their first save folders while
                // neither snapshot has a save_folders map yet.
                Some(now) if now.is_object() && added.is_object() => {
                    changed |= merge(now, &Value::Object(Default::default()), added)?;
                }
                Some(_) => return Err(CHANGED),
                None => {
                    current.insert(key.clone(), added.clone());
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::{Duration, Instant},
    };

    #[test]
    fn a_wallpaper_clear_and_a_removed_folder_keep_independent_edits() {
        let mut before = Settings::default();
        before.wallpaper = Some("/old/picture".into());
        before.save_folders = Some([("writer".into(), "/old/writer".into())].into());
        let mut next = before.clone();
        next.wallpaper = None;
        next.save_folders.as_mut().unwrap().remove("writer");
        next.keyboard.repeat_rate_hz = 44;
        let mut current = before.clone();
        current.keyboard.repeat_delay_ms = 670;
        current.save_folders.as_mut().unwrap().insert("camera".into(), "/new/camera".into());

        let request = Request::EditSettings { before: Box::new(before), settings: Box::new(next) };
        let bytes = serde_json::to_vec(&request).unwrap();
        let Request::EditSettings { before, settings } = serde_json::from_slice(&bytes).unwrap() else { unreachable!() };
        let merged = current.with_edit(&before, &settings).unwrap().unwrap();
        assert_eq!(merged.wallpaper, None);
        assert_eq!(merged.save_folders.as_ref().unwrap().len(), 1);
        assert_eq!(merged.save_folders.as_ref().unwrap()["camera"], "/new/camera");
        assert_eq!((merged.keyboard.repeat_rate_hz, merged.keyboard.repeat_delay_ms), (44, 670));
        assert!(merged.with_edit(&before, &settings).unwrap().is_none());
        assert!(current.with_edit(&before, &before).unwrap().is_none());
        current.wallpaper = Some("/another/picture".into());
        assert_eq!(current.with_edit(&before, &settings), Err(CHANGED));
    }

    #[test]
    fn two_apps_can_choose_their_first_save_folders_at_once() {
        let before = Settings::default();
        assert!(before.save_folders.is_none());
        let mut writer = before.clone();
        writer.save_folders.get_or_insert_default().insert("writer".into(), "/writing".into());
        let mut camera = before.clone();
        camera.save_folders.get_or_insert_default().insert("camera".into(), "/photos".into());
        let saved = camera.with_edit(&before, &writer).unwrap().unwrap();
        assert_eq!(saved.save_folders.unwrap(), [("writer".into(), "/writing".into()), ("camera".into(), "/photos".into())].into());
        camera.save_folders.as_mut().unwrap().insert("writer".into(), "/new".into());
        assert_eq!(camera.with_edit(&before, &writer), Err(CHANGED));
    }

    #[test]
    fn an_edit_refusal_never_sends_a_second_write() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let limit = Duration::from_secs(5);
        peer.set_read_timeout(Some(limit)).unwrap();
        let mut client = Client::from_connected_until(stream, Instant::now() + limit).unwrap();
        let mut next = Settings::default();
        next.tip_delay_ms = 321;
        let request = Request::EditSettings { before: Box::default(), settings: Box::new(next) };
        let error = Reply::Error { message: "bad request: a setting was refused".into() };
        writeln!(peer, "{}", serde_json::to_string(&error).unwrap()).unwrap();
        assert!(matches!(client.request(&request), Err(ClientError::Server(s)) if s == "bad request: a setting was refused"));
        drop(client);
        let mut sent = String::new();
        peer.read_to_string(&mut sent).unwrap();
        assert_eq!(sent.lines().count(), 1);
    }

    #[test]
    fn the_edit_limit_includes_both_snapshots() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Client::from_connected_until(stream, Instant::now() + Duration::from_secs(20)).unwrap();
        let mut before = Box::<Settings>::default();
        before.wallpaper = Some("x".repeat(MAX_BYTES / 2));
        let mut next = before.clone();
        next.tip_delay_ms = 321;
        assert!(matches!(client.send(&Request::EditSettings { before, settings: next }), Err(ClientError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        drop(client);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}
