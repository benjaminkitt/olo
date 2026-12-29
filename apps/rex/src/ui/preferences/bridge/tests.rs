use super::*;
use crate::settings::Settings;
use crate::ui::automation::Permit;
use std::time::{Duration, Instant};

const SIZE: &str = "client.setting.terminal.typography.size";
const TABS: &str = "client.setting.interface.toolbar.layout";
const BLOCKED: &str = "client.setting.notifications.activity.status_blocked";

fn set(id: &str, value: Value) -> Edit {
    Edit::Set { id: id.into(), value }
}

fn row<'a>(rows: &'a [Row], id: &str) -> &'a Row {
    rows.iter().find(|r| r.id == id).unwrap()
}

fn apply(model: &mut SettingsModel, edit: Edit) -> Result<(), String> {
    prepare(edit)?(model).map(|_| ())
}

#[test]
fn typed_rows_preserve_range_status_and_platform_choices() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let before = rows(&model).unwrap();
    let limit = "client.setting.interface.undo_close.seconds";
    assert_eq!(before.iter().filter(|r| r.id != limit).count(), 88);
    assert_eq!(before.iter().filter(|r| r.id == limit).count(), 1);
    assert_eq!(row(&before, limit).value, Value::Number(60.0));
    assert_eq!(row(&before, TABS).choices, &["above", "left", "right"]);
    assert_eq!(row(&before, "client.setting.remote_hosts.ssh.agent").choices, &["system", "custom"]);
    let font = row(&before, SIZE);
    let range = font.range.unwrap();
    let payload = serde_json::to_value(font).unwrap();
    assert_eq!(payload["kind"], "number");
    assert_eq!(payload["range"]["step"], 1.0);
    apply(&mut model, set(SIZE, Value::Number(range.max + range.step))).unwrap();
    let mut status = row(&before, BLOCKED).clone();
    let Value::Status(channels) = &mut status.value else { panic!("expected a status") };
    channels.sound = true;
    channels.sound_name = "tap".into();
    apply(&mut model, set(BLOCKED, status.value.clone())).unwrap();
    let after = rows(&model).unwrap();
    assert_eq!(row(&after, SIZE).value, Value::Number(range.max));
    assert_eq!(row(&after, BLOCKED).value, status.value);
    assert!(row(&after, BLOCKED).changed);
    apply(&mut model, Edit::Defaults(Scope::Group("Terminal".into()))).unwrap();
    let after = rows(&model).unwrap();
    assert!(row(&after, SIZE).at_default);
    assert_eq!(row(&after, BLOCKED).value, status.value);
}

#[test]
fn typed_edits_cannot_run_commands_or_widen_a_reset() {
    let mut model = SettingsModel::from_native(&Settings::default());
    apply(&mut model, set(TABS, Value::Choice("right".into()))).unwrap();
    let expected = rows(&model).unwrap();
    for edit in [
        set("settings.defaults", Value::Text("all".into())),
        set("client.theme.import", Value::Text("/example".into())),
        set("client.setting.terminal.shell.command", Value::Choice("shell".into())),
        set(SIZE, Value::Number(f64::INFINITY)),
        set(SIZE, Value::Number(f64::NAN)),
        set(TABS, Value::Text("left".into())),
        set(TABS, Value::Choice("below".into())),
        Edit::Defaults(Scope::Setting("all".into())),
        Edit::Defaults(Scope::Group("all".into())),
        Edit::Revert(Scope::Setting("client.setting.interface".into())),
    ] {
        assert!(apply(&mut model, edit).is_err());
    }
    assert_eq!(rows(&model).unwrap(), expected);
}

#[test]
fn opening_the_native_panel_does_not_move_the_embedded_revert_point() {
    let mut model = SettingsModel::from_native(&Settings::default());
    apply(&mut model, set(SIZE, Value::Number(11.0))).unwrap();
    apply(&mut model, Edit::BeginEdit).unwrap();
    apply(&mut model, set(SIZE, Value::Number(15.0))).unwrap();
    model.begin_edit();
    assert!(!model.changed(SIZE));
    assert!(model.changed_in_host(SIZE));
    apply(&mut model, Edit::Revert(Scope::Setting(SIZE.into()))).unwrap();
    assert_eq!(model.number(SIZE), 11.0);
    assert!(!model.changed_in_host(SIZE));
    assert!(model.changed(SIZE));
    model.revert(SIZE).unwrap();
    assert_eq!(model.number(SIZE), 15.0);
    apply(&mut model, Edit::Revert(Scope::All)).unwrap();
    assert_eq!(model.number(SIZE), 11.0);
}

#[test]
fn desktop_sidebar_changes_update_the_live_row_without_writing_a_choice() {
    let test = "ui::preferences::bridge::tests::desktop_sidebar_changes_update_the_live_row_without_writing_a_choice";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let hub = crate::hub::RexHub::test_offline(|_| {});
    let profile = crate::test_dir::new("rex-sidebar-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let saved = || std::fs::read(profile.path().join("preferences.json")).unwrap();
    let edit = |request| hub.rt.block_on(submit(request)).unwrap();
    let sidebar = "client.setting.interface.window.sidebar_text_size";
    let shown = || {
        let rows = snapshot().unwrap();
        let s = row(&rows, sidebar);
        (s.value.clone(), s.at_default, s.changed)
    };
    edit(set(SIZE, Value::Number(14.)));
    edit(Edit::BeginEdit);
    let original = saved();
    for (input, expected) in [(1., 10.), (21., 16.), (f32::NAN, 12.), (15., 15.)] {
        assert!(otalk::follow_title_size(input));
        assert!(!otalk::follow_title_size(input));
        assert_eq!(shown(), (Value::Number(expected), true, false));
        assert_eq!(saved(), original);
    }
    edit(set(sidebar, Value::Number(15.)));
    let pinned = saved();
    assert_eq!(shown(), (Value::Number(15.), false, true));
    assert!(!otalk::follow_title_size(16.));
    assert_eq!(shown(), (Value::Number(15.), false, true));
    assert_eq!(saved(), pinned);
    let only = Scope::Setting(sidebar.into());
    edit(Edit::Revert(only.clone()));
    assert_eq!(shown(), (Value::Number(16.), true, false));
    assert_eq!(saved(), original);

    edit(set(sidebar, Value::Number(12.)));
    edit(Edit::BeginEdit);
    edit(Edit::Defaults(only.clone()));
    assert_eq!(shown(), (Value::Number(16.), true, true));
    assert_eq!(saved(), original);
    assert!(otalk::follow_title_size(10.));
    edit(Edit::Revert(only));
    assert_eq!(shown(), (Value::Number(12.), false, false));
    let change = |args| otalk::update(|model| model.apply(sidebar, &args)).unwrap();
    change(json!({"reset":true,"increase":1}));
    assert_eq!(shown(), (Value::Number(11.), false, true));
    change(json!({"decrease":20}));
    assert_eq!(shown(), (Value::Number(8.), false, true));
    change(json!({"increase":100}));
    assert_eq!(shown(), (Value::Number(32.), false, true));
    change(json!({"reset":true}));
    assert_eq!(shown(), (Value::Number(10.), true, true));
    assert_eq!(saved(), original);
    assert_eq!(row(&snapshot().unwrap(), SIZE).value, Value::Number(14.));
}

#[test]
fn queued_settings_reply_after_the_private_save_and_live_update() {
    let test = "ui::preferences::bridge::tests::queued_settings_reply_after_the_private_save_and_live_update";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let hub = crate::hub::RexHub::test_offline(|_| {});
    assert!(crate::preferences::snapshot().is_err());
    assert!(hub.rt.block_on(submit(Edit::BeginEdit)).is_err());
    assert!(open(None).is_err());
    let profile = crate::test_dir::new("rex-bridge-client-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    assert!(open(Some("settings.defaults")).is_err());
    let before_start = hub.rt.block_on(submit(set(SIZE, Value::Number(12.0)))).unwrap();
    assert_eq!(row(&before_start, SIZE).value, Value::Number(12.0));

    assert!(crate::ui::HUB.set(hub.clone()).is_ok());
    hub.rt.block_on(submit(Edit::BeginEdit)).unwrap();
    let first = submit(set(SIZE, Value::Number(14.0)));
    let last = submit(set(SIZE, Value::Number(17.0)));
    // Await in reverse order. Each reply belongs to its own edit.
    assert_eq!(row(&hub.rt.block_on(last).unwrap(), SIZE).value, Value::Number(17.0));
    assert_eq!(row(&hub.rt.block_on(first).unwrap(), SIZE).value, Value::Number(14.0));
    assert_eq!(hub.state.lock().unwrap().settings.font_size, 17.0);
    let saved = || SettingsModel::load(profile.path(), &Settings::default()).unwrap().number(SIZE);
    assert_eq!(saved(), 17.0);

    // The client disconnects after validation and before the file write.
    let (permit, submission) = Permit::test(Instant::now() + Duration::from_secs(10));
    let edit = prepare(set(SIZE, Value::Number(21.0))).unwrap();
    let result = super::super::write(
        Box::new(move |model| {
            let result = edit(model)?;
            submission.cancel();
            Ok(result)
        }),
        permit,
    );
    assert!(result.is_err());
    assert_eq!(saved(), 17.0);
    assert_eq!(hub.state.lock().unwrap().settings.font_size, 17.0);

    let reverted = hub.rt.block_on(submit(Edit::Revert(Scope::All))).unwrap();
    assert_eq!(row(&reverted, SIZE).value, Value::Number(12.0));
    assert_eq!(hub.state.lock().unwrap().settings.font_size, 12.0);
    assert_eq!(saved(), 12.0);

    // Simulate a write failure without touching any real settings.
    let file = profile.path().join("preferences.json");
    std::fs::rename(&file, profile.path().join("saved")).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(hub.rt.block_on(submit(set(SIZE, Value::Number(24.0)))).is_err());
    assert_eq!(snapshot().unwrap(), reverted);
    assert_eq!(hub.state.lock().unwrap().settings.font_size, 12.0);
}
