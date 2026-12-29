use super::*;
use crate::settings::Settings;

fn loaded(model: &mut SettingsModel, source: &str) -> Draft {
    let (effect, reply) = ThemeEdit::read("load", source).unwrap().apply(model).unwrap();
    assert_eq!(effect, Effect::None);
    serde_json::from_value(reply["draft"].clone()).unwrap()
}

fn request(operation: &str, draft: &Draft) -> Result<ThemeEdit, String> {
    ThemeEdit::read(operation, &serde_json::to_string(draft).unwrap())
}

#[test]
fn a_theme_survives_a_profile_upgrade_another_selection_and_a_rename() {
    let root = tempfile::tempdir().unwrap();
    let native = Settings::default();
    SettingsModel::from_native(&native).save(root.path()).unwrap();
    let old = std::fs::read_to_string(root.path().join("preferences.json")).unwrap();
    assert!(!old.contains("custom_themes"));
    let mut model = SettingsModel::load(root.path(), &native).unwrap();
    let mut draft = loaded(&mut model, "light");
    draft.name = "Sea glass".into();
    draft.colors[0] = "#fefefe".into();
    draft.colors[3] = "#122334".into();
    draft.colors[5] = "#423110".into();
    draft.colors[21] = "#223344".into();
    draft.colors[261] = "#fedcba".into();
    draft.extended = true;
    let save = request("save", &draft).unwrap();
    assert!(save.confirmation().unwrap().1.contains("Sea glass"));
    assert_eq!(save.apply(&mut model).unwrap().0, Effect::Palette);
    let mut copy = loaded(&mut model, "saved:Sea glass");
    copy.original.clear();
    copy.name = "China blue".into();
    request("save", &copy).unwrap().apply(&mut model).unwrap();
    model.save(root.path()).unwrap();
    let mut reopened = SettingsModel::load(root.path(), &native).unwrap();
    assert_eq!(reopened.custom_names(false).count(), 2);
    assert_eq!(reopened.text(LIGHT), "China blue");
    reopened.change_theme("sea GLASS", ThemeMode::Light).unwrap();
    assert_eq!(reopened.preview(&native, &olo_theme::Palette::light()), draft.theme().unwrap());
    let mut edit = loaded(&mut reopened, "light");
    edit.name = "Deep water".into();
    edit.colors[0] = "#060820".into();
    request("save", &edit).unwrap().apply(&mut reopened).unwrap();
    assert_eq!(reopened.text(DARK), "Deep water");
    assert_eq!(reopened.text(LIGHT), "");
    assert!(reopened.custom_by_name("Sea glass").is_none());
    assert!(reopened.custom_by_name("China blue").is_some());

    let current = loaded(&mut reopened, "dark");
    let remove = request("delete", &current).unwrap();
    assert!(remove.confirmation().unwrap().1.contains("Deep water"));
    remove.apply(&mut reopened).unwrap();
    assert!(reopened.custom_by_name("Deep water").is_none());
    assert_eq!(reopened.text(DARK), "");
    assert!(reopened.custom_by_name("China blue").is_some());
}

#[test]
fn imported_palettes_remain_selectable_after_revert_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    model.begin_edit();
    let light = root.path().join("Orchard.ghostty");
    let dark = root.path().join("Evening.itermcolors");
    std::fs::write(&light, "background = #fff8dc\nforeground = #220e06\npalette = 17=#784322\npalette = 17=#0ad728").unwrap();
    std::fs::write(
        &dark,
        concat!(
            "<plist><dict><key>Background Color</key><dict>",
            "<key>Red Component</key><real>0.1</real><key>Green Component</key><real>0.2</real>",
            "<key>Blue Component</key><real>0.3</real></dict></dict></plist>"
        ),
    )
    .unwrap();
    for path in [light, dark] {
        assert_eq!(model.import_theme(&path).unwrap(), Effect::Palette);
        std::fs::remove_file(path).unwrap();
    }
    let selected = model.choices.palettes.clone();
    assert_eq!(model.text(LIGHT), "Orchard");
    assert_eq!(model.text(DARK), "Evening");
    assert!(model.flag(EXT_LIGHT) && !model.flag(EXT_DARK));
    model.revert("themes").unwrap();
    assert_eq!(model.text(LIGHT), "");
    assert_eq!(model.text(DARK), "");
    model.save(root.path()).unwrap();

    let mut restored = SettingsModel::load(root.path(), &native).unwrap();
    assert_eq!(restored.custom_names(false).collect::<Vec<_>>(), ["Orchard"]);
    assert_eq!(restored.custom_names(true).collect::<Vec<_>>(), ["Evening"]);
    restored.change_theme("orchard", ThemeMode::Light).unwrap();
    restored.change_theme("EVENING", ThemeMode::Dark).unwrap();
    assert_eq!(restored.choices.palettes, selected);
    assert!(restored.flag(EXT_LIGHT) && !restored.flag(EXT_DARK));
    let draft = loaded(&mut restored, "saved:Orchard");
    assert_eq!(draft.kept, [17]);
    assert_eq!(draft.colors[ROLES + 17], "#0ad728");
    assert!(restored.change_theme("Orchard", ThemeMode::Dark).is_err());
    assert_eq!(restored.choices.palettes, selected);
}

#[test]
fn importing_over_a_saved_name_never_replaces_it_without_approval() {
    let root = tempfile::tempdir().unwrap();
    let mut model = SettingsModel::from_native(&Settings::default());
    let path = root.path().join("Harbor.ghostty");
    std::fs::write(&path, "background = #fcf9d3\nforeground = #421200").unwrap();
    model.import_theme(&path).unwrap();
    let saved = model.choices.clone();
    model.import_theme(&path).unwrap();
    assert_eq!(model.choices, saved);
    for name in ["Harbor", "HARbor", "Classic Light", "beos-dark", "a=b", "Bad\u{202e}name"] {
        let path = root.path().join(name);
        std::fs::write(&path, "background = #221012\nforeground = #ffffff").unwrap();
        assert!(model.import_theme(&path).is_err(), "{name}");
        assert_eq!(model.choices, saved);
    }
    for i in 1..LIMIT {
        let next = root.path().join(format!("Island {i}"));
        std::fs::copy(&path, &next).unwrap();
        model.import_theme(&next).unwrap();
    }
    model.import_theme(&path).unwrap();
    let full = model.choices.clone();
    let extra = root.path().join("One more");
    std::fs::copy(&path, &extra).unwrap();
    assert!(model.import_theme(&extra).is_err());
    model.import_theme(&path).unwrap();
    assert_eq!(model.choices, full);
}

#[test]
fn approved_import_keeps_both_palettes_and_uses_only_the_reviewed_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let path = dir.path().join("Orchard.ghostty");
    std::fs::write(&path, "background = #ffffff\nforeground = #142536").unwrap();
    model.import_theme(&path).unwrap();
    model.begin_edit();
    let first = model.choices.palettes[LIGHT].clone();
    let before = model.choices.clone();
    std::fs::write(&path, "background = #fff8dc\nforeground = #223344").unwrap();
    let review = model.review_import(&path).unwrap();
    assert!(review.confirmation().unwrap().contains("Orchard (2)"));
    assert_eq!(model.choices, before);
    std::fs::remove_file(path).unwrap();
    let stale = review.clone();
    assert_eq!(review.apply(&mut model).unwrap(), LIGHT);
    let second = model.choices.palettes[LIGHT].clone();
    assert_eq!(second.background.to_hex(), "#fff8dc");
    let accepted = model.choices.clone();
    assert!(stale.apply(&mut model).is_err());
    assert_eq!(model.choices, accepted);
    model.revert("themes").unwrap();
    assert_eq!(model.choices.palettes[LIGHT], first);
    model.save(dir.path()).unwrap();
    let mut reopened = SettingsModel::load(dir.path(), &native).unwrap();
    reopened.change_theme("Orchard (2)", ThemeMode::Light).unwrap();
    assert_eq!(reopened.choices.palettes[LIGHT], second);
    reopened.change_theme("Orchard", ThemeMode::Light).unwrap();
    assert_eq!(reopened.choices.palettes[LIGHT], first);
}

#[test]
fn an_invalid_or_outdated_editor_cannot_replace_either_palette() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let mut draft = loaded(&mut model, "dark");
    assert!(request("save", &draft).is_err());
    draft.name = "Night ferry".into();
    let mut invalid = draft.clone();
    invalid.colors[3] = "ffaa".into();
    assert!(request("save", &invalid).is_err());
    invalid.colors.clear();
    assert!(request("save", &invalid).is_err());
    request("save", &draft).unwrap().apply(&mut model).unwrap();
    let mut duplicate = loaded(&mut model, "saved:Night ferry");
    let remove = request("delete", &duplicate).unwrap();
    duplicate.original.clear();
    duplicate.name = "night FERRY".into();
    let saved = model.choices.clone();
    assert!(request("save", &duplicate).unwrap().apply(&mut model).is_err());
    assert_eq!(model.choices, saved);
    model.apply(LIGHT, &json!({"value":"4=#0acc71"})).unwrap();
    let newer = model.choices.clone();
    assert!(remove.apply(&mut model).is_err());
    assert!(request("save", &draft).unwrap().apply(&mut model).is_err());
    assert_eq!(model.choices, newer);
}

#[test]
fn generating_and_resetting_extended_slots_never_changes_the_running_theme() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let mut draft = loaded(&mut model, "light");
    let saved = model.choices.clone();
    draft.colors[22] = "#122334".into();
    draft.colors[261] = "#071523".into();
    draft.kept = vec![16, 255];
    let generate = request("generate", &draft).unwrap();
    assert!(generate.confirmation().is_none());
    let (effect, reply) = generate.apply(&mut model).unwrap();
    let changed: Draft = serde_json::from_value(reply["draft"].clone()).unwrap();
    assert_eq!(effect, Effect::None);
    assert!(changed.extended);
    assert_eq!(changed.colors[22], draft.colors[22]);
    assert_eq!(changed.colors[261], draft.colors[261]);
    assert_eq!(changed.colors[..22], draft.colors[..22]);
    let (_, reply) = request("standard", &changed).unwrap().apply(&mut model).unwrap();
    let reset: Draft = serde_json::from_value(reply["draft"].clone()).unwrap();
    assert!(reset.kept.is_empty());
    assert!(!reset.extended);
    assert_eq!(reset.theme().unwrap().palette[16..], default_palette()[16..]);
    assert_eq!(model.choices, saved);
}

#[test]
fn the_editor_loads_each_active_palette_even_when_appearance_is_forced() {
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let scheme = "client.setting.interface.appearance.scheme";
    let palette = "client.setting.terminal.colors.palette";
    model.apply(scheme, &json!({"value":"dark"})).unwrap();
    model.apply(EXT_LIGHT, &json!({"value":true})).unwrap();
    model.apply(DARK, &json!({"value":"27=#ff11cc"})).unwrap();
    let dark = loaded(&mut model, "dark");
    assert_eq!(dark.colors[ROLES + 27], "#ff11cc");
    model.apply(EXT_DARK, &json!({"value":false})).unwrap();
    let unchanged = model.choices.clone();
    let light = loaded(&mut model, "light");
    assert!(light.extended);
    let dark = loaded(&mut model, "dark");
    assert!(!dark.extended);
    assert_eq!(dark.theme().unwrap().palette[16..], default_palette()[16..]);
    assert_eq!(model.choices, unchanged);
    let look = olo_kit::theme::palette();
    assert_eq!(dark.theme().unwrap().palette, model.preview(&native, &look).palette);
    assert_eq!(loaded(&mut model, "current").colors, dark.colors);
    model.apply(scheme, &json!({"value":"light"})).unwrap();
    assert_eq!(light.theme().unwrap().palette, model.preview(&native, &look).palette);
    assert_eq!(loaded(&mut model, "current").colors, light.colors);
    let mut copy = light;
    copy.name = "May skies".into();
    model.apply(palette, &json!({"value":true})).unwrap();
    assert_eq!(loaded(&mut model, "light").colors, copy.colors);
    let mut stale = model.clone();
    stale.apply(EXT_LIGHT, &json!({"value":false})).unwrap();
    assert!(request("save", &copy).unwrap().apply(&mut stale).is_err());
    request("save", &copy).unwrap().apply(&mut model).unwrap();
}
