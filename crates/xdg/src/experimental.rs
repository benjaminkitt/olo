//! Desktop features selected in Preferences. The kit and app_server
//! publish changes to their own process when they receive the settings.

use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
};

// The low bit is the setting. Count every change so a slow lookup can't
// refill a cache with stale entries after two quick switches.
static OTALK: AtomicU64 = AtomicU64::new(0);

/// Changes whenever the visible set of apps changes. A worker may finish
/// after two switches, even when the setting has returned to its old value.
pub fn generation() -> u64 {
    OTALK.load(Ordering::Relaxed)
}

/// Whether this process should offer OTalk apps. Off until enabled.
pub fn otalk_enabled() -> bool {
    generation() & 1 != 0
}

/// Returns true when this changes the set of visible applications.
pub fn set_otalk_enabled(enabled: bool) -> bool {
    OTALK.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n & 1 != u64::from(enabled)).then_some(n.wrapping_add(1))).is_ok()
}

/// OTalk uses this namespace for installed apps, previews and panels.
pub fn is_otalk_id(id: &str) -> bool {
    id.starts_with("olo.otalk.")
}

pub(crate) fn visible(id: &str) -> bool {
    !is_otalk_id(id) || otalk_enabled()
}

/// A menu can still hold a command from before the switch.
pub(crate) fn check_enabled(otalk: bool) -> io::Result<()> {
    if otalk && !otalk_enabled() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "OTalk is turned off."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{desktop_entry, launcher, open};
    use std::fs;

    const APP: &str = "olo.otalk.0123456789abcdef01234567";
    const KIND: &str = "application/x-olo-otalk-notebook";

    #[test]
    fn an_old_menu_cannot_launch_an_app_after_otalk_is_turned_off() {
        crate::in_private_config(&["launcher"], |_, root| {
            let apps = root.join("home/.local/share/applications");
            fs::create_dir_all(&apps).unwrap();
            let file = apps.join(format!("{APP}.desktop"));
            let body = format!("[Desktop Entry]\nType=Application\nName=Notebook\nExec=otalk open notebook %F\nStartupWMClass={APP}\nX-Olo-Otalk={APP}\n");
            fs::write(&file, &body).unwrap();
            fs::write(apps.join("copy.desktop"), body.replace(&format!("StartupWMClass={APP}\n"), "")).unwrap();
            fs::write(apps.join("class.desktop"), body.replace(&format!("X-Olo-Otalk={APP}\n"), "")).unwrap();
            // A last-component match must not turn a hidden app ID into an unrelated app.
            fs::write(apps.join("other.preview.desktop"), "[Desktop Entry]\nType=Application\nName=Preview\nExec=preview\n").unwrap();
            assert!(!otalk_enabled());
            assert!(desktop_entry::find("other.preview").is_some());
            assert!(desktop_entry::find("olo.otalk.preview").is_none());
            assert!(desktop_entry::parse_file(&file).is_none());
            assert!(launcher::read(&file).is_none());
            assert!(desktop_entry::all_cached().iter().all(|e| !e.is_otalk()));

            let entries = desktop_entry::all_with_otalk(true);
            assert!(desktop_entry::find_among_with_otalk(&entries, APP, true).is_some());
            for id in [APP, "copy", "class", "0123456789abcdef01234567"] {
                assert!(desktop_entry::find_among(&entries, id).is_none(), "{id}");
            }
            let off = desktop_entry::stamps();
            assert!(set_otalk_enabled(true));
            let on = desktop_entry::stamps();
            assert_ne!(off, on);
            assert!(!set_otalk_enabled(true));
            assert_eq!(on, desktop_entry::stamps());
            assert!(desktop_entry::all_cached().iter().any(|e| e.id == APP));
            assert!(desktop_entry::all_with_otalk(false).iter().all(|e| !e.is_otalk()));
            let entry = desktop_entry::find(APP).unwrap();
            let copy = desktop_entry::find("copy").unwrap();
            let launch = launcher::Launch::of(&copy, None).unwrap();
            let argv = open::launch_line(&entry).unwrap();
            assert!(desktop_entry::find("class").unwrap().is_otalk());
            assert!(set_otalk_enabled(false));
            assert_ne!(on, desktop_entry::stamps());
            assert!(desktop_entry::all_cached().iter().all(|e| !e.is_otalk()));
            assert!(entry.command().is_none());
            assert!(open::launch_line(&entry).is_none());
            assert!(launcher::Launch::of(&copy, None).is_none());
            let err = open::spawn_entry(&argv, &entry, |_| panic!("asked for an activation token"), false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            let err = launch.start_allowed_in(&root.join("trust"), |_| panic!("started the launcher")).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(fs::read_to_string(file).unwrap(), body);
        });
    }

    #[test]
    fn open_with_and_default_apps_follow_the_switch_without_losing_saved_choices() {
        crate::in_private_config(&["handlers"], |_, root| {
            let apps = root.join("home/.local/share/applications");
            let choices = open::choices_file();
            fs::create_dir_all(&apps).unwrap();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let file = format!("{APP}.desktop");
            fs::write(apps.join(&file), format!("[Desktop Entry]\nType=Application\nName=Notebook\nExec=otalk open notebook %f\nMimeType={KIND};{KIND}-other;\n")).unwrap();
            fs::write(apps.join("normal.desktop"), format!("[Desktop Entry]\nType=Application\nName=Editor\nExec=editor %f\nMimeType={KIND};\n")).unwrap();
            fs::write(apps.join("mimeapps.list"), format!("[Default Applications]\n{KIND}={file};normal.desktop;\n")).unwrap();
            let saved = format!("[Default Applications]\n{KIND}={file};\n{KIND}-mixed={file};normal.desktop;\n[Open With]\n{KIND}={file};\n");
            fs::write(&choices, &saved).unwrap();
            let cached = || open::handler_cached(KIND).as_ref().and_then(open::handler_id);
            let mirror = || open::for_others(root, &choices).1.unwrap();
            let has_notebook = |apps: &[open::Handler]| apps.iter().any(|h| open::handler_id(h).as_ref() == Some(&file));
            for enabled in [false, true, false, true] {
                set_otalk_enabled(enabled);
                assert!(open::offer_cached(KIND).is_none());
                let expected = if enabled { file.as_str() } else { "normal.desktop" };
                assert_eq!(cached().as_deref(), Some(expected));
                assert_eq!(open::handler_of_id(&file).is_some(), enabled);
                assert_eq!(open::is_chosen(KIND), enabled);
                assert_eq!(open::is_offered_set(KIND), enabled);
                let offer = open::offer(KIND);
                assert_eq!(offer.default.as_deref(), Some(expected));
                assert_eq!(has_notebook(&offer.handlers), enabled);
                assert!(open::offer_cached(KIND).is_some());
                assert_eq!(has_notebook(&open::every_app()), enabled);
                assert_eq!(has_notebook(&open::handlers_for(&format!("{KIND}-other"))), enabled);
                assert_eq!(open::mime_cache(&apps).unwrap().contains(&file), enabled);
                let copy = mirror();
                assert_eq!(copy.contains(&file), enabled);
                assert!(copy.contains("normal.desktop;"));
                assert_eq!(fs::read_to_string(&choices).unwrap(), saved);
            }
        });
    }
}
