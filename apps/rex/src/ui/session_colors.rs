//! The OTalk workspace identifies a selection by a profile-local token.
//! The native session address and the key used to generate tokens stay in Rex.

use super::{PinnedWorkspace, RexWindow, TerminalSurface, WinRole, WindowCx, wins};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::OnceLock,
    time::Duration,
};

static KEY: OnceLock<[u8; 32]> = OnceLock::new();

fn profile_key(profile: &Path) -> io::Result<[u8; 32]> {
    let dir = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(profile)?;
    if !olo_kit::store::lock_folder(&dir, Duration::from_millis(500))? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let path = profile.join("session-colors.key");
    let mut bytes = [0; 32];
    match File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(&path) {
        Ok(mut file) => {
            let meta = file.metadata()?;
            if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != dir.metadata()?.uid() || meta.nlink() != 1 || meta.len() != 32 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            file.read_exact(&mut bytes)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for block in bytes.chunks_exact_mut(16) {
                block.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            }
            olo_kit::store::write_private(&path, &bytes)?;
        }
        Err(e) => return Err(e),
    }
    Ok(bytes)
}

fn token(key: &[u8; 32], host: &str, session: &str) -> String {
    let mut hash = blake3::Hasher::new_keyed(key);
    hash.update(b"olo-rex-session-color-v1");
    hash.update(&(host.len() as u64).to_le_bytes());
    hash.update(host.as_bytes());
    hash.update(session.as_bytes());
    hash.finalize().to_hex()[..32].to_owned()
}

#[derive(Default)]
pub(in crate::ui) struct Colors {
    reported: bool,
    selected: Option<(String, String, String)>,
    last: Option<String>,
}

impl RexWindow {
    fn color_location(&self) -> Option<(&str, &str)> {
        self.presentation
            .pinned
            .as_ref()
            .map(PinnedWorkspace::location)
            .or_else(|| self.active_session.as_deref().map(|s| (self.active_host.as_str(), s)))
            .filter(|(host, session)| !host.is_empty() && !session.is_empty())
    }

    pub(in crate::ui) fn report_session(&mut self, cx: &mut olo_kit::Cx<Self>) {
        let location = self.color_location();
        let seen = &self.presentation.colors;
        if seen.reported && seen.selected.as_ref().map(|(host, id, _)| (host.as_str(), id.as_str())) == location {
            return;
        }
        let selected = location.map(|(host, id)| {
            let opaque = KEY.get().map_or_else(String::new, |k| token(k, host, id));
            (host.to_owned(), id.to_owned(), opaque)
        });
        cx.emit(format!("session:{}", selected.as_ref().map_or("", |(_, _, key)| key.as_str())));
        self.presentation.colors.reported = true;
        self.presentation.colors.selected = selected;
    }
}

impl TerminalSurface {
    /// Run once at startup, before the first terminal opens. A damaged
    /// settings file leaves session colors unavailable until it is fixed.
    pub fn prepare_session_colors(profile: &Path) {
        if crate::alternate::profile() != Some(profile) {
            return;
        }
        match profile_key(profile) {
            Ok(key) => {
                let _ = KEY.set(key);
            }
            Err(error) => tracing::warn!(?error, "Rex couldn’t load the private key for session colors"),
        }
    }

    /// A new color is published only for the session the terminal still
    /// displays. An initial view can contain a request from a saved window.
    pub fn session_color(&self, value: &str, cx: &mut WindowCx) {
        if value.len() > 40 {
            return;
        }
        self.0.update(cx, |v, _| {
            let prior = &mut v.presentation.colors.last;
            if prior.as_deref() == Some(value) || prior.replace(value.to_owned()).is_none() {
                return;
            }
            let Some((key, color)) = value.split_once(':') else { return };
            if key.len() != 32 || !(color.is_empty() || color.len() == 7 && color.starts_with('#') && color[1..].bytes().all(|b| b.is_ascii_hexdigit())) {
                return;
            }
            let Some((host, session, token)) = &v.presentation.colors.selected else { return };
            if key != token || v.color_location() != Some((host.as_str(), session.as_str())) {
                return;
            }
            // Each workspace sees the same order, including the origin.
            // The OTalk receiver updates its keep without posting a request.
            let event = format!("session-color:{key}:{}", color.to_ascii_lowercase());
            for slot in wins().map.values().filter(|s| s.role == WinRole::Workspace) {
                let next = event.clone();
                slot.handle.update(move |_, cx| cx.emit(next));
            }
        });
    }
}
