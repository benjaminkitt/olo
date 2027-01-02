//! File ▸ Apps Allowed…: the programs allowed an item for good (Approve
//! Always, when a program asked for an item by its reference: Weather's
//! key), each taken back here (Ben, 2026-11-15: "once i allow the weather
//! app to use the passwords item it should keep that approval forever,
//! not until the next restart … make it so the dialog has both an
//! 'Approve Always' and 'Approve Once' with 'Approve Always' the primary
//! choice"). Kept in the vault (`vault::Allowed`), so across restarts and
//! upgrades; taken back, the person is asked again the next time the
//! program wants it.

use chrono::{DateTime, Utc};
use olo_kit::{
    ClickEvent, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, agent, canvas, div, metrics as m, px,
    style, theme,
    widgets::{Button, ScrollView, StringView, button_row},
};

use crate::{app, store::Job, vault::Allowed};

/// A row's height: the program's name, and the item under it.
const ROW: f32 = 46.0;

pub struct AllowedView {
    list: ScrollHandle,
    focus: FocusHandle,
}

impl AllowedView {
    pub fn new(cx: &mut Cx<Self>) -> AllowedView {
        let focus = FocusHandle::new();
        focus.focus(cx);
        AllowedView { list: ScrollHandle::new(), focus }
    }
}

/// When it was allowed, as the person reads dates.
fn since(at: &DateTime<Utc>) -> String {
    olo_kit::tr!("since {}", olo_kit::when::local_day(at.timestamp()).written(true, true))
}

impl View for AllowedView {
    type Message = ();

    fn message(&mut self, _: (), cx: &mut Cx<Self>) {
        cx.invalidate();
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        app().allowed_window = None;
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::words::tr("Apps Allowed"));
        let a = app();
        let p = theme::palette();
        agent::protect(cx, !a.app_login.grants.is_empty());
        let message = match (a.allowed.is_empty(), a.app_login.grants.is_empty()) {
            (true, true) => olo_kit::words::tr("No app may have an item without asking. When one asks for an item, Approve Always allows it for good, and it’s listed here to take back."),
            (false, true) => olo_kit::words::tr("These apps may have these items whenever they ask. Take one back and Passwords asks you again the next time."),
            (true, false) => olo_kit::words::tr("Saved logins"),
            (false, false) => olo_kit::words::tr("App permissions"),
        };
        let mut rows = div().w_full().flex().flex_col();
        for allowed in &a.allowed {
            let name = crate::asker_name(allowed);
            // (An app's ID tells it from another of the same name. A long
            // name is cut before it, not with it.)
            let id = allowed.app.as_ref().map_or_else(String::new, |app| format!(" ({})", app.app_id));
            let what = a.reference_named(&allowed.reference);
            let item = format!("{what}, {}", since(&allowed.since));
            let allowed = allowed.clone();
            rows = rows.child(
                div()
                    .w_full()
                    .h(px(ROW))
                    .flex_shrink_0()
                    .px(px(m::SPACING))
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child({
                        let short: SharedString = name.strip_suffix(&id).unwrap_or(&name).to_owned().into();
                        let (name, id, what, item): (SharedString, SharedString, SharedString, SharedString) = (name.into(), id.into(), what.into(), item.into());
                        let key = style::key((&name, &id, &item));
                        canvas(move |g, b| {
                            let p = theme::palette();
                            let width = b.size.width;
                            let font = style::ui_font(FontWeight::NORMAL);
                            let (y, ink) = (b.center().y - px(8.0), style::c(p.list_item_text));
                            // (With a point to spare, as each part begins on a
                            // device pixel.)
                            let left = if id.is_empty() { width } else { width - style::text_width(id.clone(), style::PLAIN_SIZE, font.clone()) - px(1.0) };
                            let mut t = style::label_fit(g, b.left(), y, style::Align::Left, short.clone(), style::PLAIN_SIZE, font.clone(), ink, left.max(width * 0.25));
                            if !id.is_empty() {
                                t = t.union(&style::label_fit(g, t.right(), y, style::Align::Left, id.clone(), style::PLAIN_SIZE, font.clone(), ink, b.right() - t.right()));
                            }
                            // (The day is shown whole, or in the tip alone.)
                            let whole = style::text_width(item.clone(), style::SMALL_SIZE, font.clone()) <= width;
                            let shown = if whole { &item } else { &what };
                            let d = style::label_fit(g, b.left(), b.center().y + px(9.0), style::Align::Left, shown.clone(), style::SMALL_SIZE, font, style::disabled_text(&p), width);
                            if !whole {
                                g.note_cut(item.clone(), d);
                            }
                            agent::record(g, agent::Node { role: "ListItem", name: Some(name.clone()), value: Some(item.clone()), bounds: t.union(&d), enabled: true, ..Default::default() });
                        })
                        .paint_key(key)
                        .flex_1()
                        .h_full()
                    })
                    .child(Button::new("Take Back").on_click(move |_: &ClickEvent, _| app().take_back(&allowed))),
            );
        }
        // The old permission can still be here after an app is installed
        // again. Number matching rows in approval order. Passwords can't
        // infer which installation is current from an app name.
        let mut groups = std::collections::HashMap::new();
        let grants: Vec<_> = a
            .app_login
            .grants
            .iter()
            .map(|grant| {
                let owner = &grant.scope.owner;
                let name = format!("{} ({})", owner.app, owner.app_id);
                let target = crate::app_login::view::target(&grant.scope);
                let key = (name, grant.login.as_str(), target);
                let number = groups.entry(key.clone()).or_insert(0usize);
                *number += 1;
                (grant, key, *number)
            })
            .collect();
        for (grant, key, number) in grants {
            let id = grant.id;
            let count = groups[&key];
            let (name, login, target) = key;
            let mut details = div().flex_1().min_w_0().flex().flex_col().child(StringView::private_lines(name, 36).bold(true)).child(StringView::private_lines(login.to_owned(), 36));
            for line in target.lines() {
                details = details.child(StringView::private_lines(line.to_owned(), 36).dim(true));
            }
            if count > 1 {
                use olo_keychain::app_login::Purpose;
                let position = olo_kit::tr!("{} of {}", number, count);
                details = details.child(StringView::new(olo_kit::tr!("Approval: {}", position)).wrap(true));
                let mut reference = format!("{} {:016x}", olo_kit::words::tr("Revision"), grant.scope.owner.epoch);
                if let Purpose::RemoteDesktop { certificate: bytes, .. } | Purpose::RexSsh { host_key: bytes, .. } = &grant.scope.purpose {
                    let fingerprint = bytes[..6].iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":");
                    reference.push_str(&format!(" · {} {fingerprint}", olo_kit::words::tr("Fingerprint:")));
                }
                details = details.child(StringView::private_lines(reference, 36).dim(true));
            }
            rows = rows.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .p(px(m::SPACING))
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(details)
                    .child(Button::new("Take Back").on_click(move |_: &ClickEvent, _| app().revoke_login(id))),
            );
        }
        drop(a);
        let list = ScrollView::new(&self.list).background(p.list_background).child(rows);
        let buttons = button_row().child(Button::new("Done").default(true).on_click(|_: &ClickEvent, cx| cx.close_window()));
        crate::view::sheet(message.to_owned(), list, buttons).track_focus(&self.focus).on_key_down(|e: &KeyDownEvent, cx| {
            if e.keystroke.key == "escape" {
                cx.stop_propagation();
                cx.close_window();
            }
        })
    }
}

impl crate::Passwords {
    /// File ▸ Apps Allowed…: opened, or brought forward.
    pub fn show_allowed(&mut self) {
        if let Some(w) = self.allowed_window.as_ref().filter(|w| w.is_open()) {
            olo_kit::raise(Some(w));
            return;
        }
        let options = olo_kit::WindowOptions::new("Apps Allowed", 520.0, 300.0).min_size(400.0, 220.0).dialog().child();
        self.allowed_window = Some(olo_kit::open_window(options, AllowedView::new));
    }

    /// An approval for good, taken back.
    pub fn take_back(&mut self, allowed: &Allowed) {
        self.allowed.retain(|a| !a.same(allowed));
        self.store.send(Job::TakeBack(allowed.clone()));
        self.changed();
    }
}

#[cfg(test)]
mod tests {
    use crate::{app, test_app};
    use olo_kit::lint;

    #[test]
    fn apps_allowed_distinguishes_another_installation_before_taking_back_its_login() {
        use olo_keychain::app_login::Grant;
        use olo_kit::{MouseButton, agent, px, size};
        use std::sync::mpsc;

        const TEST: &str = "allowed::tests::apps_allowed_distinguishes_another_installation_before_taking_back_its_login";
        let Some(_main) = test_app::start_own(TEST, [1000, 700]) else { return };
        let (tx, jobs) = mpsc::channel();
        let (sheet, worker) = {
            let mut a = app();
            let worker = a.store.hold(tx);
            a.allowed.push(crate::vault::Allowed { program: "olo-weather".into(), app: None, reference: "op://Personal/Weather/key".into(), since: chrono::Utc::now() });
            a.app_login.grants = [1, 2]
                .map(|number| {
                    let mut scope = crate::vault::app_login::tests::scope();
                    scope.owner.installation = [number; 16];
                    Grant { id: [number + 4; 16], scope, login: "Office".into() }
                })
                .into();
            a.show_allowed();
            (a.allowed_window.clone().unwrap(), worker)
        };
        test_app::drawn(&sheet, |cx| cx.resize_window(size(px(520.0), px(600.0))));
        lint::settle(&sheet);
        let at = test_app::drawn(&sheet, |cx| {
            assert!(agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            let center = |text: &str| nodes.iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str() == text)).map(|n| n.bounds.center().y);
            let first = center("Approval: 1 of 2").expect("earlier approval");
            let last = center("Approval: 2 of 2").expect("later approval");
            assert!(center("App permissions").expect("mixed item and login permissions") < first);
            assert!(last > first);
            let mut buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == "Take Back")).map(|n| n.bounds.center()).collect();
            buttons.sort_by(|a, b| f32::from(a.y).total_cmp(&f32::from(b.y)));
            assert_eq!(buttons.len(), 3);
            assert!(buttons[1].y < first && buttons[2].y > first && buttons[2].y < last);
            buttons[2]
        });
        for down in [true, false] {
            test_app::drawn(&sheet, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        let Ok((_, crate::store::Job::TakeBackLogin(id))) = jobs.recv_timeout(lint::DRAWN_GUARD) else { panic!("expected a revocation") };
        assert_eq!(id, [6; 16]);
        app().store.hold(worker);
        sheet.close();
    }

    #[test]
    fn apps_allowed_changes_its_title_with_the_open_sheet() {
        const TEST: &str = "allowed::tests::apps_allowed_changes_its_title_with_the_open_sheet";
        let Some(_main) = test_app::start_own(TEST, [1000, 700]) else { return };
        app().show_allowed();
        let sheet = app().allowed_window.clone().unwrap();
        assert_eq!(test_app::drawn(&sheet, |cx| cx.window_title().to_string()), "Apps Allowed");
        olo_kit::words::set("de");
        olo_kit::refresh_all_windows();
        lint::until_drawn(&sheet, "the German Done button", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().map(|s| s.as_str()) == Some("Fertig") && n.enabled));
        assert_eq!(test_app::drawn(&sheet, |cx| cx.window_title().to_string()), "Erlaubte Apps");
        sheet.close();
    }
}
