//! Deskbar only needs the bundled names and icons. The host opens the
//! chosen app and owns its profile, independently of the focused window.

use super::{Launchers, Menu, authoring};
use olo_kit::app_kit::pool;

// Keep the app sources and the OTalk runtime out of Deskbar. A test
// checks this list against every package in data/otalk/apps.
const APPS: &[(&str, &str, &str)] = &[
    ("activity", "Activity", "activity"),
    ("billing", "Billing", "otalk-invoice"),
    ("clatter", "Clatter", "otalk-clatter"),
    ("compare", "Compare", "otalk-compare"),
    ("convert", "Convert", "ruler"),
    ("databases", "Databases", "otalk-databases"),
    ("departures", "Departures", "otalk-train"),
    ("calculator", "DeskCalc", "calculator"),
    ("diskusage", "DiskUsage", "disk-usage"),
    ("draw", "Draw", "otalk-draw"),
    ("fieldbook", "Fieldbook", "otalk-fieldbook"),
    ("fontbook", "Font Book", "otalk-fontbook"),
    ("hours", "Hours", "otalk-hours"),
    ("mixer", "Mixer", "sound"),
    ("rex", "Olo Rex Client", "rex"),
    ("paint", "Paint", "otalk-paint"),
    ("pantry", "Pantry", "otalk-pantry"),
    ("quiz", "Quiz", "otalk-cards"),
    ("rdp", "Remote Desktop", "remote-desktop"),
    ("notebook", "Research Notebook", "styled-edit"),
    ("sam", "Sam and the O Rings", "games"),
    ("screenshot", "Screenshot", "screenshot"),
    ("recorder", "Sound Recorder", "otalk-recorder"),
    ("tables", "Tables", "otalk-tables"),
    ("tracker", "Tracker", "tracker"),
    ("upkeep", "Upkeep", "otalk-upkeep"),
];

fn available(apps: &Launchers) -> bool {
    apps.otalk.is_some() && apps.installed.otalk.is_some()
}

pub(super) fn menu(apps: &Launchers) -> Option<Menu> {
    if !available(apps) {
        return None;
    }
    let mut menu = Menu::new("OTalk Apps");
    for &(id, title, icon) in APPS {
        menu = menu.item(title, format!("otalk-app:{id}")).icon(icon);
    }
    Some(menu.sorted())
}

pub(super) fn offered(apps: &Launchers, id: &str) -> bool {
    available(apps) && APPS.iter().any(|app| app.0 == id)
}

pub(super) fn launch(apps: &Launchers, id: &str) {
    let Some(path) = apps.installed.otalk.clone().filter(|_| offered(apps, id)) else { return };
    let access = apps.access();
    let id = id.to_owned();
    pool::run(move || {
        if authoring::pilot().as_ref() == Some(&path)
            && access.enabled()
            && let Err(e) = olo_xdg::open::spawn(&[path.into_os_string(), "bundled".into(), id.clone().into()])
        {
            tracing::warn!("launch OTalk app {id}: {e}");
        }
    })
    .detach();
}

#[cfg(test)]
mod tests;
