//! Edit ▸ Undo and Redo for Preferences' changes (`olo_kit::undo`, as every
//! app's): a change made with a panel's control is kept as the settings it
//! changed, each where it is in the settings (its JSON path) with what it
//! was and what it became. Undo puts back what they were and Redo what
//! they became, those alone: a change made since to anything else (another
//! panel, the Deskbar, an agent) stays. A slider dragged or a field typed
//! in is one step (`olo_kit::undo::History::done_merging`). Named for the
//! control: Edit ▸ Undo “Play a sound when Olo starts”.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use olo_kit::undo::{History, Purpose};
use olo_protocol::{AppOpacity, Settings};
use serde_json::Value;

/// One setting changed: where (its keys from the top), and what it was and
/// became (None: not there).
#[derive(Debug, Clone, PartialEq)]
pub struct Diff {
    pub path: Vec<String>,
    before: Setting,
    after: Setting,
}

#[derive(Debug, Clone, PartialEq)]
enum Setting {
    Json(Option<Value>),
    // Each slider has its own history. The first edit can also add a row.
    OpacitySlider { index: usize, value: u8 },
    AddOpacityRow(Option<usize>),
    // Remove Rule and Restore from Backup can affect several rows
    // for one app. Their order decides which rule applies.
    OpacityRows(Vec<(usize, AppOpacity)>),
    // A restore can put unchanged rows in a different order. Keep the
    // app IDs alone so replay doesn't write back an old slider value.
    OpacityOrder(Vec<String>),
}

/// The server sends back the settings it kept. Reverse the history move
/// only if the rejected step is still on top.
pub fn refused_otalk_disable(history: &mut History<Vec<Diff>>, purpose: Purpose) {
    let undo = purpose == Purpose::Undo;
    let next = if undo { history.next_redo() } else { history.next_undo() };
    let Some(step) = next else { return };
    let disabling = step.change.iter().any(|diff| {
        let value = if undo { &diff.before } else { &diff.after };
        diff.path == ["otalk_enabled"] && matches!(value, Setting::Json(Some(Value::Bool(false))))
    });
    if !disabling {
        return;
    }
    let rejected = if undo { history.take_redo() } else { history.take_undo() };
    if let Some(step) = rejected {
        history.put_back(purpose, step.name, step.change);
    }
}

/// What changed from `a` to `b`, setting by setting.
pub fn diff(a: &Settings, b: &Settings) -> Vec<Diff> {
    let (Ok(mut va), Ok(mut vb)) = (serde_json::to_value(a), serde_json::to_value(b)) else { return Vec::new() };
    // Each app's save folder is a setting of its own, also where the
    // settings held no folders before the change. Kept as the whole map,
    // Undo of the first choice would take the map away, and app_server
    // keeps the folders it has when a client leaves them out; Redo would
    // put an old map over another app's later choice.
    for settings in [&mut va, &mut vb] {
        if let Value::Object(settings) = settings {
            settings.entry("save_folders").or_insert_with(|| Value::Object(Default::default()));
        }
    }
    let mut out = Vec::new();
    walk(&mut Vec::new(), Some(&va), Some(&vb), &mut out);
    if let (Some(old), Some(new)) = (&a.tiling.app_opacity, &b.tiling.app_opacity)
        && old != new
    {
        opacity_changes(old, new, &mut out);
    }
    out
}

// One app's slider run can span a settings update from another client.
// Only the IDs whose rules changed belong to this step. Moving down a
// row when another app disappears doesn't count as a change.
fn opacity_changes(old: &[AppOpacity], new: &[AppOpacity], out: &mut Vec<Diff>) {
    let mut by_app = BTreeMap::<&str, [Vec<(usize, &AppOpacity)>; 2]>::new();
    for (side, rules) in [old, new].into_iter().enumerate() {
        for (i, rule) in rules.iter().enumerate() {
            by_app.entry(&rule.app_id).or_default()[side].push((i, rule));
        }
    }
    if old.iter().map(|r| &r.app_id).ne(new.iter().map(|r| &r.app_id)) {
        // Match repeated IDs in priority order. An insertion or removal
        // on its own leaves the surviving rows in the same relative order.
        let mut positions = vec![None; old.len()];
        for [before, after] in by_app.values() {
            for ((i, _), (j, _)) in before.iter().zip(after) {
                positions[*i] = Some(*j);
            }
        }
        if !positions.into_iter().flatten().is_sorted() {
            let ids = |rules: &[AppOpacity]| Setting::OpacityOrder(rules.iter().map(|r| r.app_id.clone()).collect());
            out.push(Diff { path: vec!["tiling".into(), "app_opacity".into()], before: ids(old), after: ids(new) });
        }
    }
    for (id, [before, after]) in by_app {
        if before.iter().map(|(_, r)| r).eq(after.iter().map(|(_, r)| r)) {
            continue;
        }
        let path = vec!["tiling".into(), "app_opacity".into(), id.into()];
        // A slider edits the first matching rule. Removing an app or
        // changing its other rows replaces all its rules together.
        if after.is_empty() || before.iter().skip(1).map(|(_, r)| r).ne(after.iter().skip(1).map(|(_, r)| r)) {
            let snapshot = |rows: Vec<(usize, &AppOpacity)>| Setting::OpacityRows(rows.into_iter().map(|(i, r)| (i, r.clone())).collect());
            out.push(Diff { path, before: snapshot(before), after: snapshot(after) });
            continue;
        }
        let (index, new) = after[0];
        let (at, focused, unfocused) = if let Some(&(at, old)) = before.first() {
            (at, old.focused, old.unfocused)
        } else {
            out.push(Diff { path: path.clone(), before: Setting::AddOpacityRow(None), after: Setting::AddOpacityRow(Some(index)) });
            (index, 100, 100)
        };
        for (field, from, to) in [("focused", focused, new.focused), ("unfocused", unfocused, new.unfocused)] {
            if from != to {
                let mut path = path.clone();
                path.push(field.into());
                out.push(Diff { path, before: Setting::OpacitySlider { index: at, value: from }, after: Setting::OpacitySlider { index, value: to } });
            }
        }
    }
}

fn walk(path: &mut Vec<String>, a: Option<&Value>, b: Option<&Value>, out: &mut Vec<Diff>) {
    if a == b || path.as_slice() == ["tiling", "app_opacity"] {
        return;
    }
    match (a, b) {
        (Some(Value::Object(ma)), Some(Value::Object(mb))) => {
            let mut keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                path.push(k.clone());
                walk(path, ma.get(k), mb.get(k), out);
                path.pop();
            }
        }
        _ => out.push(Diff { path: path.clone(), before: Setting::Json(a.cloned()), after: Setting::Json(b.cloned()) }),
    }
}

/// A run's next change folded into the step so far: what each setting
/// was before the run, and what it is now.
pub fn merge(step: &mut Vec<Diff>, next: Vec<Diff>) {
    for d in next {
        match step.iter_mut().find(|s| s.path == d.path) {
            Some(s) => s.after = d.after,
            None => step.push(d),
        }
    }
}

/// `s` with the step's settings as they were (`redo` false) or became.
pub fn apply(s: &Settings, step: &[Diff], redo: bool) -> Option<Settings> {
    #[derive(Default)]
    struct Sliders {
        index: usize,
        undo_add: bool,
        focused: Option<u8>,
        unfocused: Option<u8>,
    }
    let mut v = serde_json::to_value(s).ok()?;
    let mut sliders = BTreeMap::<&str, Sliders>::new();
    let mut replace = BTreeSet::new();
    let mut missing = Vec::new();
    let mut order = None;
    for d in step {
        match if redo { &d.after } else { &d.before } {
            Setting::Json(value) => set_at(&mut v, &d.path, value.clone()),
            Setting::OpacitySlider { index, value } => {
                let [_, _, id, field] = d.path.as_slice() else { return None };
                let entry = sliders.entry(id).or_default();
                entry.index = *index;
                match field.as_str() {
                    "focused" => entry.focused = Some(*value),
                    "unfocused" => entry.unfocused = Some(*value),
                    _ => return None,
                }
            }
            Setting::AddOpacityRow(index) => {
                let entry = sliders.entry(d.path.last()?).or_default();
                if let Some(i) = index {
                    entry.index = *i;
                } else {
                    entry.undo_add = true;
                }
            }
            Setting::OpacityRows(rows) => {
                replace.insert(d.path.last()?.as_str());
                missing.extend_from_slice(rows);
            }
            Setting::OpacityOrder(ids) => order = Some(ids),
        }
    }
    // A step from before app_server knew the number of a security key's
    // touches has only whether three of them type: a number chosen since
    // would win over it. (`keep_server_support` puts the step's own there.)
    let touches = ["security", "keys", "touches"];
    let has = |path: &[&str]| step.iter().any(|d| d.path == path);
    if has(&["security", "keys", "three_touches_type"]) && !has(&touches) {
        set_at(&mut v, &touches.map(String::from), None);
    }
    let mut settings: Settings = serde_json::from_value(v).ok()?;
    if let Some(rules) = &mut settings.tiling.app_opacity
        && (!sliders.is_empty() || !replace.is_empty() || order.is_some())
    {
        rules.retain_mut(|rule| {
            let id = rule.app_id.as_str();
            let Some(edit) = sliders.remove(id) else { return !replace.contains(id) };
            rule.focused = edit.focused.unwrap_or(rule.focused);
            rule.unfocused = edit.unfocused.unwrap_or(rule.unfocused);
            // Undo the first edit by removing the row only if the other
            // slider still has its default. Keep explicit 100/100 rows.
            !edit.undo_add || rule.focused != 100 || rule.unfocused != 100
        });
        for (id, edit) in sliders {
            if !edit.undo_add {
                missing.push((edit.index, AppOpacity { app_id: id.into(), focused: edit.focused.unwrap_or(100), unfocused: edit.unfocused.unwrap_or(100) }));
            }
        }
        // Reinsert duplicate rules together so the same one wins.
        missing.sort_unstable_by_key(|(i, _)| *i);
        for (i, rule) in missing {
            rules.insert(i.min(rules.len()), rule);
        }
        if let Some(order) = order {
            // Reorder only rows that are still here. Leave a rule added
            // by another client in its own slot.
            let mut slots = BTreeMap::<&str, VecDeque<usize>>::new();
            for (i, rule) in rules.iter().enumerate() {
                slots.entry(&rule.app_id).or_default().push_back(i);
            }
            let mut indices: Vec<_> = order.iter().filter_map(|id| slots.get_mut(id.as_str())?.pop_front()).collect();
            let ordered: Vec<_> = indices.iter().map(|&i| rules[i].clone()).collect();
            indices.sort_unstable();
            for (i, rule) in indices.into_iter().zip(ordered) {
                rules[i] = rule;
            }
        }
    }
    Some(settings)
}

fn set_at(v: &mut Value, path: &[String], to: Option<Value>) {
    let Some((last, parents)) = path.split_last() else {
        if let Some(to) = to {
            *v = to;
        }
        return;
    };
    let mut at = v;
    for k in parents {
        let Value::Object(map) = at else { return };
        at = map.entry(k.clone()).or_insert_with(|| Value::Object(Default::default()));
    }
    let Value::Object(map) = at else { return };
    match to {
        Some(to) => {
            map.insert(last.clone(), to);
        }
        None => {
            map.remove(last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_otalk_disables_keep_undo_and_redo_available_to_retry() {
        let off = Settings::default();
        let on = Settings { otalk_enabled: Some(true), ..off.clone() };
        let mut history = History::default();
        history.done("Enable OTalk", diff(&off, &on));
        for _ in 0..2 {
            let step = history.take_undo().unwrap();
            history.record(Purpose::Undo, step.name, step.change);
            refused_otalk_disable(&mut history, Purpose::Undo);
            assert_eq!(history.next_undo().unwrap().change, diff(&off, &on));
            assert!(!history.can_redo());
        }
        history.done("Defaults", diff(&on, &off));
        let step = history.take_undo().unwrap();
        history.record(Purpose::Undo, step.name, step.change);
        for _ in 0..2 {
            let step = history.take_redo().unwrap();
            history.record(Purpose::Redo, step.name, step.change);
            refused_otalk_disable(&mut history, Purpose::Redo);
            assert_eq!(history.next_redo().unwrap().name, "Defaults");
            assert_eq!(history.next_undo().unwrap().name, "Enable OTalk");
        }
    }

    #[test]
    fn refused_otalk_defaults_leave_unrelated_changes_alone() {
        let off = Settings::default();
        let on = Settings { otalk_enabled: Some(true), ..off.clone() };
        let other = Settings { workspace_count: on.workspace_count + 1, ..on.clone() };
        let mut history = History::default();
        history.done("Workspaces", diff(&on, &other));
        for action in ["Defaults", "Revert", "Enable OTalk"] {
            history.done(action, diff(&on, &off));
            refused_otalk_disable(&mut history, Purpose::Do);
            assert_eq!(history.next_undo().unwrap().name, "Workspaces");
            assert!(!history.can_redo());
        }
        refused_otalk_disable(&mut history, Purpose::Do);
        let step = history.take_undo().unwrap();
        assert!(apply(&other, &step.change, false).unwrap() == on);
        assert!(!history.can_undo());
    }

    /// A change kept as what it changed: undone, those settings go back,
    /// and a change made meanwhile to another stays; redone, they're as
    /// they became.
    #[test]
    fn undo_puts_back_just_what_changed() {
        let a = Settings::default();
        let mut b = a.clone();
        b.startup_sound = !a.startup_sound;
        let d = diff(&a, &b);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].path, ["startup_sound"]);
        // Meanwhile, something else changed elsewhere.
        let mut now = b.clone();
        now.workspace_count = a.workspace_count + 2;
        let undone = apply(&now, &d, false).unwrap();
        assert_eq!(undone.startup_sound, a.startup_sound);
        assert_eq!(undone.workspace_count, a.workspace_count + 2);
        let redone = apply(&undone, &d, true).unwrap();
        assert_eq!(redone.startup_sound, b.startup_sound);
    }

    /// An app's save folder is undone and redone by itself. Undo of the
    /// first folder ever chosen sends an empty map, which app_server
    /// takes as "none chosen" (it keeps what it has when the map is left
    /// out, so Undo would do nothing). Redo puts this app's folder back
    /// beside one chosen for another app meanwhile.
    #[test]
    fn a_save_folder_is_undone_and_redone_by_its_own_entry() {
        use std::path::Path;

        use olo_kit::save_folder::{choose, chosen};
        let none = Settings::default();
        assert_eq!(none.save_folders, None);
        let mut first = none.clone();
        choose(&mut first, "olo-styled-edit", Some(Path::new("/home/ada/Scratch")));
        let step = diff(&none, &first);
        assert_eq!(step.len(), 1, "{step:?}");
        assert_eq!(step[0].path, ["save_folders", "olo-styled-edit"]);

        let undone = apply(&first, &step, false).unwrap();
        assert_eq!(undone.save_folders, Some(Default::default()), "sent as an empty map, never left out");

        let mut later = undone.clone();
        choose(&mut later, "olo-viewer", Some(Path::new("/home/ada/Pictures")));
        let redone = apply(&later, &step, true).unwrap();
        assert_eq!(chosen(&redone, "olo-styled-edit").as_deref(), Some(Path::new("/home/ada/Scratch")));
        assert_eq!(chosen(&redone, "olo-viewer").as_deref(), Some(Path::new("/home/ada/Pictures")));
    }

    #[test]
    fn window_opacity_undo_and_redo_keep_later_rules() {
        let start = Settings::default();
        let mut mail = start.clone();
        mail.tiling.set_app_opacity("olo.mail", Some((90, 60)));
        let step = diff(&start, &mail);
        let mut now = mail.clone();
        now.tiling.set_app_opacity("olo.browser", Some((80, 50)));
        let mut undone = apply(&now, &step, false).unwrap();
        assert_eq!(undone.tiling.app_opacities(), &now.tiling.app_opacities()[1..]);

        // An agent adds another rule between Undo and Redo.
        undone.tiling.set_app_opacity("olo.calendar", Some((100, 100)));
        let redone = apply(&undone, &step, true).unwrap();
        now.tiling.set_app_opacity("olo.calendar", Some((100, 100)));
        assert_eq!(redone.tiling.app_opacities(), now.tiling.app_opacities());
    }

    #[test]
    fn window_opacity_undo_restores_the_row_in_place_and_respects_older_servers() {
        let mut start = Settings::default();
        for id in ["olo.browser", "olo.mail", "olo.calendar"] {
            start.tiling.set_app_opacity(id, Some((100, 100)));
        }
        let mut removed = start.clone();
        removed.tiling.set_app_opacity("olo.mail", None);
        let step = diff(&start, &removed);
        removed.tiling.set_app_opacity("olo.calendar", Some((80, 50)));
        start.tiling.set_app_opacity("olo.calendar", Some((80, 50)));
        let undone = apply(&removed, &step, false).unwrap();
        assert_eq!(undone.tiling.app_opacities(), start.tiling.app_opacities());
        assert_eq!(apply(&undone, &step, true).unwrap().tiling.app_opacities(), removed.tiling.app_opacities());
        removed.tiling.app_opacity = None;
        for redo in [false, true] {
            assert_eq!(apply(&removed, &step, redo).unwrap().tiling.app_opacity, None);
        }
    }

    #[test]
    fn window_opacity_undo_preserves_the_other_slider() {
        let mut start = Settings::default();
        start.tiling.set_app_opacity("olo.mail", Some((100, 80)));
        let mut now = start.clone();
        now.tiling.set_app_opacity("olo.mail", Some((90, 80)));
        let step = diff(&start, &now);
        now.tiling.set_app_opacity("olo.mail", Some((90, 50)));
        let undone = apply(&now, &step, false).unwrap();
        assert_eq!(undone.tiling.app_opacity("olo.mail"), (100, 50));
        assert_eq!(apply(&undone, &step, true).unwrap().tiling, now.tiling);
    }

    #[test]
    fn window_opacity_first_slider_keeps_an_independent_choice() {
        let start = Settings::default();
        let mut now = start.clone();
        now.tiling.set_app_opacity("olo.mail", Some((90, 100)));
        let step = diff(&start, &now);
        assert!(apply(&now, &step, false).unwrap().tiling.app_opacities().is_empty());
        now.tiling.set_app_opacity("olo.mail", Some((90, 50)));
        let undone = apply(&now, &step, false).unwrap();
        assert_eq!(undone.tiling.app_opacity("olo.mail"), (100, 50));
        assert_eq!(apply(&undone, &step, true).unwrap().tiling, now.tiling);
    }

    #[test]
    fn window_opacity_redo_preserves_a_later_active_choice() {
        let mut start = Settings::default();
        start.tiling.set_app_opacity("olo.mail", Some((100, 100)));
        let mut now = start.clone();
        now.tiling.set_app_opacity("olo.mail", Some((100, 60)));
        let step = diff(&start, &now);
        let mut undone = apply(&now, &step, false).unwrap();
        assert_eq!(undone.tiling, start.tiling);
        undone.tiling.set_app_opacity("olo.mail", Some((85, 100)));
        assert_eq!(apply(&undone, &step, true).unwrap().tiling.app_opacity("olo.mail"), (85, 60));
    }

    #[test]
    fn window_opacity_undo_restores_interleaved_rows_without_reverting_later_edits() {
        let rule = |id: &str, focused| AppOpacity { app_id: id.into(), focused, unfocused: 100 };
        let mut start = Settings::default();
        start.tiling.app_opacity = Some(vec![rule("olo.mail", 90), rule("olo.browser", 85), rule("olo.mail", 60)]);
        let mut restored = start.clone();
        restored.tiling.app_opacity.as_mut().unwrap().swap(0, 1);
        let step = diff(&start, &restored);
        for settings in [&mut start, &mut restored] {
            settings.tiling.set_app_opacity("olo.browser", Some((85, 45)));
            settings.tiling.set_app_opacity("olo.calendar", Some((80, 70)));
        }
        let undone = apply(&restored, &step, false).unwrap();
        assert_eq!(undone.tiling, start.tiling);
        assert_eq!(apply(&undone, &step, true).unwrap().tiling, restored.tiling);
    }

    #[test]
    fn window_opacity_undo_restores_duplicate_rules_in_priority_order() {
        let rule = |id: &str, focused| AppOpacity { app_id: id.into(), focused, unfocused: 100 };
        let mut start = Settings::default();
        let browser = rule("olo.browser", 85);
        let calendar = rule("olo.calendar", 70);
        start.tiling.app_opacity = Some(vec![rule("olo.mail", 90), rule("olo.mail", 60), browser.clone(), calendar.clone()]);
        let mut restored = start.clone();
        restored.tiling.app_opacity = Some(vec![browser, calendar, rule("olo.mail", 80)]);
        let step = diff(&start, &restored);
        let undone = apply(&restored, &step, false).unwrap();
        assert_eq!(undone.tiling.app_opacity("olo.mail"), (90, 100));
        assert_eq!(undone.tiling, start.tiling);
        assert_eq!(apply(&undone, &step, true).unwrap().tiling, restored.tiling);
    }

    #[test]
    fn window_opacity_slider_run_keeps_another_apps_change() {
        let mut start = Settings::default();
        start.tiling.set_app_opacity("olo.mail", Some((100, 100)));
        let mut a = start.clone();
        a.tiling.set_app_opacity("olo.mail", Some((95, 100)));
        let mut step = diff(&start, &a);
        a.tiling.set_app_opacity("olo.mail", Some((95, 50)));
        a.tiling.set_app_opacity("olo.browser", Some((80, 50)));
        let mut b = a.clone();
        b.tiling.set_app_opacity("olo.mail", Some((90, 50)));
        merge(&mut step, diff(&a, &b));
        let undone = apply(&b, &step, false).unwrap();
        start.tiling.set_app_opacity("olo.mail", Some((100, 50)));
        start.tiling.set_app_opacity("olo.browser", Some((80, 50)));
        assert_eq!(undone.tiling.app_opacities(), start.tiling.app_opacities());
        let mut later = undone;
        later.tiling.set_app_opacity("olo.mail", Some((100, 45)));
        b.tiling.set_app_opacity("olo.mail", Some((90, 45)));
        later.tiling.set_app_opacity("olo.browser", Some((70, 40)));
        b.tiling.set_app_opacity("olo.browser", Some((70, 40)));
        assert_eq!(apply(&later, &step, true).unwrap().tiling.app_opacities(), b.tiling.app_opacities());
    }

    /// A run (a slider dragged) is one step: from where it started to where
    /// it ended; nested settings by their path.
    #[test]
    fn a_run_merges() {
        let a = Settings::default();
        let mut b = a.clone();
        b.tiling.gap += 1;
        let mut step = diff(&a, &b);
        let mut c = b.clone();
        c.tiling.gap += 1;
        merge(&mut step, diff(&b, &c));
        assert_eq!(step.len(), 1);
        assert_eq!(step[0].path, ["tiling", "gap"]);
        assert_eq!(apply(&c, &step, false).unwrap().tiling.gap, a.tiling.gap);
        assert_eq!(apply(&a, &step, true).unwrap().tiling.gap, c.tiling.gap);
    }
}
