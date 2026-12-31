//! Notification sounds: a file, or a name from the freedesktop sound
//! theme (`message-new-instant` → …/sounds/freedesktop/stereo/
//! message-new-instant.oga), played in process through olo-preview's
//! player (symphonia, and the sound server's own protocol).

use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use crate::server::{Kind, Sound};

/// Notices and sound-only events follow the same desktop policy.
pub fn allowed(app: olo_protocol::notifications::AppNotifications, quiet: bool, snoozed: bool, replacing: bool) -> bool {
    app.sounds && !quiet && !snoozed && !replacing
}

/// The sound a note asks for, or ours for its kind: only important ones
/// and errors sound when the app doesn't say.
pub fn for_note(sound: &Sound, kind: Kind) -> Option<PathBuf> {
    match sound {
        Sound::File(p) => p.is_file().then(|| p.clone()),
        Sound::Name(n) | Sound::NamedAt(n, _) => themed(n),
        Sound::Default => match kind {
            Kind::Important => themed("message-new-instant"),
            Kind::Error => themed("dialog-warning"),
            _ => None,
        },
    }
}

/// A sound theme name's file: the freedesktop theme in the data dirs.
pub fn themed(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    for dir in olo_xdg::xdg_data_dirs() {
        for sub in ["stereo", ""] {
            for ext in ["oga", "ogg", "wav"] {
                let p = dir.join("sounds/freedesktop").join(sub).join(format!("{name}.{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Resolve the sound file and play it off the UI thread.
pub fn play(cue: Sound, kind: Kind) {
    if matches!(cue, Sound::Default) && !matches!(kind, Kind::Important | Kind::Error) {
        return;
    }
    std::thread::spawn(move || {
        if let Some(path) = for_note(&cue, kind) {
            let volume = if let Sound::NamedAt(_, percent) = cue { Some(f64::from(percent) / 100.0) } else { None };
            play_to_end(&path, volume);
        }
    });
}

/// Play `path` once on this thread, returning when it's done (or after
/// ten seconds).
fn play_to_end(path: &Path, volume: Option<f64>) {
    let input = olo_preview::input::Input::file(path);
    // Set the level before the first samples reach the sound server.
    let player = olo_preview::audio::Player::start_with(&input, volume.is_none());
    if let Some(level) = volume {
        player.set_volume(level);
        player.set_playing(true);
    }
    let start = Instant::now();
    while !player.state.finished.load(Ordering::Relaxed) && player.state.error.lock().unwrap().is_none() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let the server drain what it has before the stream goes.
    std::thread::sleep(Duration::from_millis(200));
}

/// Play `path` once on this thread, its stream as loud as `loudness`
/// says for the output it plays to (the start-up chime: a set loudness,
/// whatever the person's volume; not at all if it says none). Returns
/// when it's done (or after ten seconds).
pub fn play_to_end_at(path: &Path, loudness: olo_preview::audio::Loudness) -> Result<(), String> {
    let input = olo_preview::input::Input::file(path);
    let player = olo_preview::audio::Player::start_at(&input, loudness);
    let start = Instant::now();
    while !player.state.finished.load(Ordering::Relaxed) && player.state.error.lock().unwrap().is_none() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some(e) = player.state.error.lock().unwrap().take() {
        return Err(e);
    }
    if !player.state.finished.load(Ordering::Relaxed) {
        return Err("Timed out playing the startup sound.".into());
    }
    // Let the server drain what it has before the stream goes.
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_without_a_banner_still_obeys_app_settings_and_quiet_hours() {
        use olo_protocol::notifications::{AppNotifications, NotificationSettings};
        let mut settings = NotificationSettings::default();
        let app = "Olo Rex Client";
        settings.apps.insert(app.into(), AppNotifications { banners: false, sounds: true, history: false });
        let policy = settings.app(app);
        assert!(allowed(policy, false, false, false));
        settings.dnd = true;
        assert!(!allowed(policy, settings.quiet(1, 0), false, false));
        assert!(!allowed(policy, false, true, false));
        assert!(!allowed(policy, false, false, true));
        settings.apps.get_mut(app).unwrap().sounds = false;
        assert!(!allowed(settings.app(app), false, false, false));
    }

    #[test]
    fn theme_names() {
        assert_eq!(themed("../etc/passwd"), None);
        assert_eq!(for_note(&Sound::Default, Kind::Information), None);
        // Where the freedesktop theme is installed, the usual names resolve.
        if Path::new("/usr/share/sounds/freedesktop/stereo/bell.oga").exists() {
            assert_eq!(themed("bell").as_deref(), Some(Path::new("/usr/share/sounds/freedesktop/stereo/bell.oga")));
            assert!(for_note(&Sound::Default, Kind::Error).is_some());
        }
    }
}
