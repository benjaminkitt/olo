use super::*;
use std::os::unix::fs::MetadataExt;

#[test]
fn quick_layout_merges_display_choices_without_replacing_the_live_tab() {
    let old = json!({
        "target":{"host":"lab", "session":"project", "tab":"work"},
        "display":"Pointer","edge":"Left","size":[560,280],"chrome":"Hover","hide_on_blur":true
    });
    let saved: Preferences = serde_json::from_value(old).unwrap();
    let before = Layout::read(&saved);
    let after = Layout { edge: Edge::Right, display: Display::Primary, sizing: SizeChoice::Percent, width: 60, height: 35, colors: Appearance::Dark, ..before };
    let data = json!({"before":before, "after":after});
    let mut forged = data.clone();
    forged["after"]["target"] = json!({"host":"other"});
    assert!(serde_json::from_value::<Edit>(forged).is_err());
    assert_eq!(
        data["before"],
        json!({
            "display":"Pointer","edge":"Left","sizing":"Small","width":70,"height":50,"hide":true,"colors":"Inherit","controls":"Hover"
        })
    );
    let mut moved = saved;
    moved.target.as_mut().unwrap().session = "other".into();
    let store = RwLock::new(moved);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("otalk/rex/terminal");
    let file = dir.join(FILE);
    commit(&dir, &store, serde_json::from_value(data.clone()).unwrap()).unwrap();
    // The standalone client can save here before OTalk was ever opened, and
    // OTalk opens no app in a folder that others can read.
    assert!(dir.ancestors().take(3).all(|folder| folder.metadata().unwrap().mode() & 0o077 == 0));
    let first = std::fs::read(&file).unwrap();
    let loaded: Preferences = serde_json::from_slice(&first).unwrap();
    assert_eq!(loaded.target, Some(Address::new("lab", "other", "work")));
    assert_eq!(Layout::read(&loaded), after);
    assert_eq!(Layout::read(&store.read().unwrap()), after);
    assert!(commit(&dir, &store, serde_json::from_value(data).unwrap()).is_err());
    for (width, height) in [(0, 90), (30, 101), (9, 10)] {
        assert!(commit(&dir, &store, Edit { before: after, after: Layout { width, height, ..after } }).is_err());
    }
    assert_eq!(std::fs::read(file).unwrap(), first);
    assert_eq!(Layout::read(&store.read().unwrap()), after);
}

#[test]
fn a_failed_quick_layout_save_keeps_the_open_controls() {
    let parent = tempfile::NamedTempFile::new().unwrap();
    let store = RwLock::new(Preferences::default());
    let before = Layout::read(&store.read().unwrap());
    let after = Layout { controls: Chrome::Hidden, hide: true, ..before };
    assert!(commit(parent.path(), &store, Edit { before, after }).is_err());
    assert_eq!(Layout::read(&store.read().unwrap()), before);
}

#[test]
fn pinned_percentage_follows_the_chosen_display_and_presets_leave_percentage_mode() {
    let mut settings = Preferences { proportion: Some((70, 35)), ..Default::default() };
    for (display, namespace) in [(Display::Active, "rex-quick-terminal-active"), (Display::Pointer, "rex-quick-terminal-pointer"), (Display::Primary, "rex-quick-terminal")] {
        settings.display = display;
        let layer = settings.options().layer.unwrap();
        assert_eq!(layer.namespace, namespace);
        assert_eq!(layer.keyboard, olo_kit::LayerKeyboard::Exclusive);
    }
    assert_eq!(settings.dimensions((1280., 800.)), (896., 280.));
    assert_eq!(settings.dimensions((1920., 1080.)), (1344., 378.));
    assert_eq!(settings.dimensions((800., 600.)), (560., 220.));
    assert_eq!(settings.dimensions((300., 200.)), (300., 200.));
    settings.change("quick.free");
    assert!(settings.options().layer.is_none());
    settings.change("quick.bottom");
    assert_eq!(settings.dimensions((1280., 800.)), (896., 280.));
    for (preset, expected) in [("quick.small", (560., 280.)), ("quick.medium", (880., 380.)), ("quick.large", (1080., 600.))] {
        settings.proportion = Some((60, 60));
        assert!(settings.change(preset));
        assert_eq!(settings.dimensions((1280., 800.)), expected);
    }
}

#[test]
fn the_quick_terminal_editor_distinguishes_an_inactive_chord_from_no_assignment() {
    let mut profile = olo_protocol::KeyboardProfile::default();
    let id = olo_protocol::shortcuts::QUICK_TERMINAL;
    assert_eq!(key_event(&profile, ""), "quick-key:");
    profile.shortcuts.insert(id.into(), vec!["Ctrl+F12".into()]);
    assert_eq!(key_event(&profile, ""), "quick-key-unavailable");
    assert_eq!(key_event(&profile, "⌃F12"), "quick-key:⌃F12");
    profile.shortcuts.insert(id.into(), vec![]);
    assert_eq!(key_event(&profile, ""), "quick-key:");
}
