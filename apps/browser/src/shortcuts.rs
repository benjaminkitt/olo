use crate::{APP, Browser};
use olo_kit::{Cx, KeyDownEvent, Keystroke, keys, menu};
use olo_kit_base::keys::{app_side, generation};
use olo_protocol::{app_keys::APP_KEYS, shortcuts::working_keys};
use std::cell::RefCell;

pub(super) const NUMBERED_TABS: [&str; 8] = ["tab-1", "tab-2", "tab-3", "tab-4", "tab-5", "tab-6", "tab-7", "tab-8"];

#[derive(Default)]
struct Alternatives {
    generation: Option<u64>,
    keys: Vec<(keys::Shortcut, &'static str)>,
}

// The menu handles the first shortcut on each item. Keep the others
// (such as F5 for Reload) until the profile or keyboard layout changes.
fn alternative(k: &Keystroke) -> Option<&'static str> {
    thread_local! {
        static OTHERS: RefCell<Alternatives> = RefCell::default();
    }
    if !k.modifiers.control && !k.modifiers.alt && !olo_protocol::shortcuts::assignable_alone(keys::evdev(&k.key)) {
        return None;
    }
    OTHERS.with_borrow_mut(|others| {
        let now = generation();
        if others.generation != Some(now) {
            let profile = keys::profile();
            others.keys.clear();
            for entry in APP_KEYS.iter().filter(|entry| entry.app == Some(APP)) {
                for keys in working_keys(entry.id, &profile).into_iter().skip(1) {
                    if let Some(shortcut) = keys.single().and_then(|chord| app_side(&chord, profile.command_key, false)) {
                        others.keys.push((shortcut, entry.command));
                    }
                }
            }
            others.generation = Some(now);
        }
        keys::presses(k).iter().find_map(|press| others.keys.iter().find_map(|(key, command)| press.presses(key).then_some(*command)))
    })
}

impl Browser {
    pub(super) fn step_tab(&mut self, step: i32, cx: &mut Cx<Self>) {
        let i = (self.selected as i32 + step).rem_euclid(self.tabs.len() as i32);
        self.select(i as usize, cx);
    }

    pub(super) fn extra_shortcut(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        let key = &event.keystroke;
        let command = if matches!(key.key.as_str(), "enter" | "return")
            && key.modifiers == olo_kit::Modifiers::shift()
            && self.finding
            && self.search.is_focused(cx)
            && !self.search.read(cx).is_composing()
        {
            "find-previous"
        } else if let Some(command) = alternative(key) {
            if menu::shortcut_command(cx, key).is_some() {
                return false;
            }
            command
        } else {
            return false;
        };
        if !self.menus(cx).iter().any(|menu| menu.find_action(command).is_some_and(|item| item.enabled)) {
            return false;
        }
        cx.capture_press(event);
        if !event.is_held {
            self.perform(command, cx);
        }
        true
    }
}
