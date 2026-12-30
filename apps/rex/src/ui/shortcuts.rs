//! Route the physical key once. A release belongs to the original pane.
use super::*;
use crate::{
    hub::client::Source,
    keymap::{KeyTarget, Scope},
};

// The kit translates Command and Control to the same menu modifier.
// Keep physical Control for the terminal unless the user assigned it.
fn control_assignment(key: &olo_kit::Keystroke) -> Option<&'static str> {
    use olo_kit_base::keys::{self, Shortcut};
    use olo_protocol::{CommandKey, app_keys, shortcuts};
    type Assignments = Vec<(Shortcut, &'static str)>;
    thread_local! {
        static KEPT: std::cell::RefCell<(u64, Assignments)> = const { std::cell::RefCell::new((u64::MAX, Vec::new())) };
    }
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        let now = keys::generation();
        if kept.0 != now {
            let profile = keys::profile();
            let assignments = profile.shortcuts.keys().filter_map(|id| {
                let entry = app_keys::by_id(id).filter(|entry| entry.app == Some(APP_ID))?;
                let chord = shortcuts::hosted_keys(id, &profile).first()?.single()?;
                let command = match profile.command_key {
                    CommandKey::Command => chord.cmd,
                    CommandKey::Alt => chord.alt,
                    CommandKey::Control => chord.ctrl,
                };
                (chord.ctrl && !command).then_some((keys::app_side(&chord, profile.command_key, false)?, entry.command))
            });
            *kept = (now, assignments.collect());
        }
        kept.1.iter().find_map(|(s, action)| olo_kit::keys::pressed(s, key).then_some(*action))
    })
}

// A file browser or viewer uses a terminal grid for display. Its keys
// belong to that block's UI. Only the terminal creator accepts VT bytes.
pub(super) fn provider_owner(block: &crate::hub::BlockRuntime) -> Option<u64> {
    (!block.creator_name.is_empty() && block.creator_name != "com.superlogical.terminal" && block.creator_name != onboarding::CREATOR && crate::alternate::profile().is_some())
        .then_some(block.frame.owner)
}

fn provider_event(source: &Source, key: &BlockKey, owner: u64, event: olo_rex_client::BlockEvent) -> bool {
    if !source.control.supports("block.event") {
        return false;
    }
    let hub = the_hub();
    let weak = Arc::downgrade(hub);
    let target = key.clone();
    let queued = source.clone();
    hub.queue_otalk(key, &source.control, async move {
        let Some(hub) = weak.upgrade() else { return };
        {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if !queued.current(&state) {
                return;
            }
            let Some((_, _, info)) = state.hosts[&target.host_key].sessions.get(&target.session_id).and_then(|view| view.find_block(&target.block_id)) else { return };
            let Some(block) = state.blocks.get(&target) else { return };
            let block = block.lock().unwrap_or_else(|e| e.into_inner());
            if block.frame.owner != owner
                || !block.data_connected
                || !block.input_ready
                || !block.is_terminal
                || block.creator_name != info.creator_name
                || info.availability.as_ref().is_some_and(|a| !a.is_ready())
            {
                return;
            }
        }
        let _ = queued.control.block_event(&target.session_id, &target.block_id, event).await;
    })
}

pub(super) fn provider_text(block: &BlockKey, owner: u64, text: &str) {
    let source = Source::capture(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), &block.host_key);
    if let Some(source) = source {
        provider_event(&source, block, owner, olo_rex_client::BlockEvent::Paste { text: text.into() });
    }
}

enum KeyRoute {
    Configured(Vec<String>),
    Provider(u64),
}

struct Forwarded {
    key: String,
    physical: Option<u32>,
    source: Source,
    block: BlockKey,
    release: olo_rex_client::KeyEvent,
    route: KeyRoute,
}

impl Forwarded {
    fn matches(&self, key: &str, physical: Option<u32>) -> bool {
        self.physical == physical && (physical.is_some() || self.key == key)
    }

    fn send(&self, event: olo_rex_client::KeyEvent) -> bool {
        let prefix = match &self.route {
            KeyRoute::Provider(owner) => return provider_event(&self.source, &self.block, *owner, olo_rex_client::BlockEvent::Key(event)),
            KeyRoute::Configured(prefix) => prefix.clone(),
        };
        let key = self.block.clone();
        let ctrl = self.source.control.clone();
        the_hub().queue_client_action(&self.source, async move {
            // handled:false can mean Rex already delivered the key.
            let _ = ctrl.client_key(&key.session_id, Some(&key.block_id), &event, Some(&prefix)).await;
        })
    }
}

#[derive(Default)]
struct Held(Vec<Forwarded>);

#[derive(Default)]
pub(super) struct ShowHints(pub(super) Option<Instant>);

impl RexWindow {
    pub(super) fn current_destination(&self) -> Option<Destination> {
        Destination::for_window(self).filter(|target| target.current(self))
    }

    pub(super) fn workspace_menu_key(&mut self, key: &olo_kit::Keystroke, command: bool, cx: &mut WindowCx) -> bool {
        let control = if key.modifiers.control && crate::alternate::profile().is_some() && olo_kit_base::keys::command_key() { control_assignment(key) } else { None };
        if !command && control.is_none() && !own_plain_shortcut(key) {
            return false;
        }
        menu::menus_beginning(cx, self.build_menu_bar());
        let active = match menu::terminal_shortcut(cx, key) {
            Some(menu::TerminalShortcut::Command(command)) => command,
            Some(menu::TerminalShortcut::DisabledPair) => {
                cx.stop_propagation();
                return true;
            }
            None => return false,
        };
        if let Some(expected) = control {
            // Quick Look ties its command to the current pane and selection.
            let assigned = active == expected || self.build_menu_bar().iter().find_map(|m| m.find_action(&active)).is_some_and(|a| a.keyed_as == Some(expected));
            let physical_control = !command;
            if key.composing || assigned != physical_control {
                // Keep the other modifier from choosing this item in the frame.
                cx.stop_propagation();
                return false;
            }
        }
        if command || control.is_some() {
            self.command_chord = Some(key.key.clone());
        }
        true
    }

    pub(super) fn configured_copy_key(&mut self, event: &KeyDownEvent, cx: &mut olo_kit::Cx<Self>) -> bool {
        let pressed = app().keymap.copy_key(event, keymap::cmd_held(&event.keystroke), cx.physical_keycode());
        match pressed {
            KeyMatch::Execute { action, args, .. } => self.execute_action(&action, args, cx),
            KeyMatch::Pending | KeyMatch::Blocked => {}
            KeyMatch::Passthrough => return false,
        }
        cx.invalidate();
        cx.stop_propagation();
        true
    }

    pub(super) fn configured_key(&mut self, event: &KeyDownEvent, cmd: bool, cx: &mut olo_kit::Cx<Self>) -> bool {
        let target = self.current_destination();
        let block = target.as_ref().and_then(Destination::block);
        let (control, creator, terminal, copying) = {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state.hosts.get(&self.active_host);
            let info = block.as_ref().and_then(|key| host?.sessions.get(&key.session_id)?.find_block(&key.block_id));
            let creator = info.filter(|(_, _, info)| info.availability.as_ref().is_none_or(|a| a.is_ready())).map(|(_, _, info)| info.creator_name.clone());
            let flags = block.as_ref().and_then(|key| state.blocks.get(key)).map(|b| {
                let b = b.lock().unwrap_or_else(|e| e.into_inner());
                (b.is_terminal, b.copy_mode.is_some())
            });
            (host.and_then(|h| h.control.clone()), creator, flags.is_some_and(|f| f.0), flags.is_some_and(|f| f.1))
        };
        let physical = cx.physical_keycode();
        let mut state = app();
        let prefix_live = state.keymap.pending();
        let key = state.keymap.handle_event(event, cmd, physical, creator.as_deref(), |id, _| {
            keymap::action_spec(id).is_some_and(|spec| {
                spec.supports_connection(control.as_ref())
                    && match spec.scope {
                        Scope::Application | Scope::Window | Scope::Host => true,
                        Scope::Session => self.active_session.is_some(),
                        Scope::Tab | Scope::Pane | Scope::Key => creator.is_some(),
                        Scope::Terminal => terminal && self.terminals_shown.get(),
                        Scope::CopyMode => copying,
                        Scope::Picker => self.overlay.is_some(),
                        Scope::Prefix => prefix_live,
                    }
            })
        });
        drop(state);
        match key {
            KeyMatch::Execute { action, args, target, prefix } => match target {
                KeyTarget::Client => self.execute_action(&action, args, cx),
                KeyTarget::Server | KeyTarget::Block => self.server_action(action, args, target == KeyTarget::Block, "key").local(self.id),
                KeyTarget::Forward => {
                    if let Some(block) = block {
                        self.forward_key(event, cmd, physical, block, KeyRoute::Configured(prefix), cx);
                    }
                }
            },
            KeyMatch::Pending | KeyMatch::Blocked => {}
            KeyMatch::Passthrough => return false,
        }
        cx.invalidate();
        cx.stop_propagation();
        true
    }

    // Releasing a key still belongs to its original pane, but holding
    // it while switching focus must never type into a different pane.
    pub(super) fn moved_provider_repeat(&mut self, event: &KeyDownEvent, cx: &mut olo_kit::Cx<Self>) -> bool {
        if !event.is_held || crate::alternate::profile().is_none() {
            return false;
        }
        let physical = cx.physical_keycode();
        let workspace = self.overlay.is_none() && self.focus.is_focused(cx);
        let held = &cx.window_state::<Held>().0;
        held.iter().any(|key| matches!(key.route, KeyRoute::Provider(_)) && key.matches(&event.keystroke.key, physical) && (!workspace || self.focused_block_key().as_ref() != Some(&key.block)))
    }

    pub(super) fn provider_key(&self, event: &KeyDownEvent, cmd: bool, block: BlockKey, owner: u64, cx: &mut olo_kit::Cx<Self>) {
        self.forward_key(event, cmd, cx.physical_keycode(), block, KeyRoute::Provider(owner), cx);
    }

    fn forward_key(&self, event: &KeyDownEvent, cmd: bool, physical: Option<u32>, block: BlockKey, route: KeyRoute, cx: &mut olo_kit::Cx<Self>) {
        let held = &mut cx.window_state::<Held>().0;
        let key = &event.keystroke;
        let press = keymap::to_forwarded_key(event, cmd, physical);
        if event.is_held {
            if let Some(original) = held.iter().find(|h| h.matches(&key.key, physical) && h.block == block) {
                original.send(press);
            }
            return;
        }
        let source = Source::capture(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), &block.host_key);
        let Some(source) = source else { return };
        let forward = Forwarded { key: key.key.clone(), physical, source, block, release: keymap::released_key(key, cmd, physical), route };
        if forward.send(press) {
            held.push(forward);
        }
    }

    pub(super) fn release_configured_key(&mut self, e: &olo_kit::KeyUpEvent, cx: &mut olo_kit::Cx<Self>) {
        let physical = cx.physical_keycode();
        let terminal = self.terminal_key_up(e, cx);
        let consumed = app().keymap.release(&e.keystroke, physical);
        let held = &mut cx.window_state::<Held>().0;
        if let Some(index) = held.iter().position(|h| h.matches(&e.keystroke.key, physical)) {
            let forward = held.swap_remove(index);
            forward.send(forward.release.clone());
            cx.stop_propagation();
        } else if consumed || terminal {
            cx.stop_propagation();
        }
    }

    pub(super) fn cancel_keys(&self, cx: &mut olo_kit::Cx<Self>) {
        new_tab::leave(cx);
        app().keymap.clear_pending();
        for forward in cx.window_state::<Held>().0.drain(..) {
            forward.send(forward.release.clone());
        }
    }

    pub(super) fn server_action(&self, action: String, args: Option<Value>, block_action: bool, origin: &'static str) -> ProviderRun {
        let Some(destination) = self.current_destination() else {
            return ProviderRun::refused("The workspace selection changed.");
        };
        let Some(window) = wins().map.get(&self.id).map(|slot| slot.handle.clone()) else { return ProviderRun::refused("The workspace closed.") };
        let key = destination.block();
        let (host, config) = {
            let st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            (Source::capture(&st, &self.active_host), Source::capture(&st, if block_action { &self.active_host } else { "local" }))
        };
        let (Some(host), Some(config)) = (host, config) else {
            return ProviderRun::refused("The action server disconnected.");
        };
        if block_action && key.is_none() {
            return ProviderRun::refused("Select a pane first.");
        }
        let permit = automation::Permit::current().unwrap_or_default();
        if let Err(error) = permit.waiting() {
            return ProviderRun::refused(error);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let session = destination.session().map(str::to_owned);
        let block = key.as_ref().map(|k| k.block_id.clone());
        let focus = host.clone();
        let invoking = config.clone();
        let deadline = Instant::now() + Duration::from_secs(30);
        let queued = the_hub().queue_client_action(&host, async move {
            if let Err(error) = permit.begin() {
                let _ = tx.send(Err(error));
                return;
            }
            // Only admitted commands get a place in the reply order.
            // A cancelled command must not release the previous result.
            let Some(order) = the_hub().order_actions(&focus) else { return };
            let output = the_hub().invoke_script(&config, &focus, &action, args, origin, session.as_deref(), block.as_deref()).await;
            let _ = tx.send(Ok((order, output)));
        });
        if !queued {
            return ProviderRun::refused("The action server disconnected.");
        }
        ProviderRun::pending(async move {
            let ((earlier, _done), answer) = rx.await.map_err(|_| "The action server disconnected.".to_owned())??;
            if let Some(earlier) = earlier {
                let _ = earlier.await;
            }
            let answer = answer?;
            for item in answer.client_actions {
                let Some(spec) = keymap::action_spec(&item.action).filter(|s| s.supported) else { continue };
                if spec.permission != keymap::Permission::RemoteControl {
                    return Err("A queued command needs local input.".into());
                }
                let command = keymap::decode_action(&item.action, item.args)?;
                let target = destination.clone();
                let call = crate::hub::client::Call::queued(host.clone(), deadline);
                let config = invoking.clone();
                let (send, run) = tokio::sync::oneshot::channel();
                window.update(move |view, cx| {
                    if send.is_closed() {
                        return;
                    }
                    let allowed = config.allowed(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()));
                    let outcome = if allowed { view.remote_provider(&target, &call, &command, "script", false, cx) } else { ProviderRun::refused("The action server or its permissions changed.") };
                    let _ = send.send(outcome);
                });
                tokio::time::timeout_at(deadline.into(), async { run.await.map_err(|_| "The workspace closed.".to_owned())?.finish().await.map_err(|e| e.message) })
                    .await
                    .map_err(|_| "The command expired.".to_owned())??;
            }
            Ok(answer.result.unwrap_or(Value::Null))
        })
    }
}

#[cfg(test)]
mod tests;
