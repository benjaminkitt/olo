use std::{collections::BTreeSet, fs, path::Path};

use super::*;
use olo_kit::menu::MenuItem;

#[test]
fn menu_tracks_the_bundled_manifests_and_icons() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let mut ids = BTreeSet::new();
    let mut titles = BTreeSet::new();
    for &(id, name, icon) in APPS {
        assert!(ids.insert(id) && titles.insert(name));
        let path = data.join("otalk/apps").join(id).join("manifest.json");
        let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(manifest["id"], id);
        assert_eq!(manifest["name"].as_str().unwrap().trim_end_matches(" (otalk)"), name);
        assert_eq!(manifest["icon"], icon);
        assert!(data.join(format!("icons/svg/{icon}.svg")).is_file(), "{id}");
    }
    for entry in fs::read_dir(data.join("otalk/apps")).unwrap() {
        let dir = entry.unwrap().path();
        if dir.join("manifest.json").is_file() {
            assert!(ids.contains(dir.file_name().unwrap().to_str().unwrap()), "Missing {}", dir.display());
        }
    }
}

#[test]
fn every_bundled_menu_command_requires_a_host_and_a_current_opt_in() {
    let mut apps = Launchers::default();
    apps.installed.otalk = Some("/test/otalk".into());
    assert!(menu(&apps).is_none() && !apps.offers("otalk-app:rex"));
    apps.set_otalk(true);
    let access = apps.access();
    let shown = menu(&apps).unwrap();
    assert_eq!(shown.items.len(), APPS.len());
    for item in shown.items {
        let MenuItem::Action(action) = item else { panic!("Expected a bundled app") };
        assert!(action.enabled && apps.offers(&action.command));
        let id = action.command.strip_prefix("otalk-app:").unwrap();
        let (_, name, icon) = APPS.iter().find(|a| a.0 == id).unwrap();
        assert_eq!(action.english.as_str(), *name);
        assert_eq!(action.icon.unwrap().as_str(), *icon);
    }
    for command in ["otalk-app:", "otalk-app:unknown", "otalk-app:../rex", "otalk-app:sam --profile /other"] {
        assert!(!apps.offers(command));
    }
    apps.set_otalk(false);
    assert!(!access.enabled() && menu(&apps).is_none() && !apps.offers("otalk-app:sam"));
    apps.set_otalk(true);
    assert!(!access.enabled() && menu(&apps).is_none() && !apps.offers("otalk-app:sam"));
}
