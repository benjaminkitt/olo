//! Settings changes run in dispatch order. A reply follows the private
//! profile write and the update of the open terminal panes.

use super::*;
use crate::settings::otalk::{self, Effect, SettingsModel};
use crate::ui::automation::Permit;

pub(super) mod appearance;
mod book;
pub mod bridge;
pub(super) mod gestures;
mod panel;
mod report;
pub(crate) use bridge::open;

pub(super) type Edit = Box<dyn FnOnce(&mut SettingsModel) -> Result<(Effect, Value), String> + Send>;
pub(super) type Done = Box<dyn FnOnce(Result<Value, String>) + Send>;

pub(super) fn enqueue(edit: Edit, done: Done) -> Result<(), String> {
    queue(edit, done, Permit::current().unwrap_or_default())
}

fn remember_opening_values() -> Result<(), String> {
    // The caller is opening a window now. Its request can finish while
    // earlier changes are still saving. Revert belongs to the open panel
    // and must see those changes before the first edit in that panel.
    if let Some(permit) = Permit::current() {
        permit.begin()?;
    }
    queue(
        Box::new(|model| {
            model.begin_edit();
            Ok((Effect::None, Value::Null))
        }),
        Box::new(|_| {}),
        Permit::default(),
    )
}

fn queue(edit: Edit, done: Done, permit: Permit) -> Result<(), String> {
    use std::sync::{LazyLock, mpsc};

    type Request = (Edit, Done, Permit);
    permit.waiting()?;
    static WRITER: LazyLock<Result<mpsc::SyncSender<Request>, std::io::Error>> = LazyLock::new(|| {
        let (send, receive) = mpsc::sync_channel::<Request>(64);
        std::thread::Builder::new().name("rex-settings".into()).spawn(move || {
            for (edit, done, permit) in receive {
                done(write(edit, permit));
            }
        })?;
        Ok(send)
    });
    WRITER.as_ref().map_err(|e| e.to_string())?.try_send((edit, done, permit)).map_err(|_| "The preferences writer is busy.".into())
}

fn write(edit: Edit, permit: Permit) -> Result<Value, String> {
    permit.waiting()?;
    let (effect, answer) = otalk::update(move |model| {
        let result = edit(model)?;
        // Only the private clone has changed. A cancelled request can
        // still stop here, before update saves and publishes it.
        permit.begin()?;
        Ok(result)
    })?;
    refresh(effect)?;
    Ok(answer)
}

fn change(edit: Edit) -> ProviderRun {
    let (send, receive) = tokio::sync::oneshot::channel();
    if let Err(e) = enqueue(
        edit,
        Box::new(move |result| {
            let _ = send.send(result);
        }),
    ) {
        return ProviderRun::failed(e);
    }
    ProviderRun::pending(async move { receive.await.map_err(|_| "The preferences writer stopped.".to_owned())? })
}

/// Toggle the saved header preference in order with edits from Preferences.
pub(super) fn toggle_headers() -> ProviderRun {
    change(Box::new(|model| {
        let id = "client.setting.interface.panes.headers";
        let value = if model.text(id) == "always_show" { "hidden" } else { "always_show" };
        Ok((model.apply(id, &json!({"value": value}))?, Value::Null))
    }))
}

pub(crate) fn sidebar_changed() {
    panel::refresh();
    broadcast_msg(WinMsg::Redraw);
}

fn refresh(effect: Effect) -> Result<(), String> {
    panel::refresh();
    super::files::picker::changed();
    if effect == Effect::None {
        return Ok(());
    }
    let Some(hub) = app_hub() else { return Ok(()) };
    let model = otalk::current();
    if matches!(effect, Effect::Desktop | Effect::All) {
        crate::alternate::refresh_launcher(model.launcher());
    }
    let look = theme::palette();
    if matches!(effect, Effect::Palette | Effect::Appearance | Effect::All) {
        hub.recolour(|settings| {
            model.apply_in(settings, look.mode);
            model.preview(settings, &look)
        });
    } else {
        model.apply_in(&mut hub.state.lock().unwrap_or_else(|e| e.into_inner()).settings, look.mode);
    }
    if matches!(effect, Effect::Cursor | Effect::All) {
        let blocks: Vec<_> = hub.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.values().cloned().collect();
        for block in blocks {
            block.lock().unwrap_or_else(|e| e.into_inner()).terminal.set_default_cursor_style(model.cursor_style(), false).map_err(|e| e.to_string())?;
        }
    }
    broadcast_msg(WinMsg::Redraw);
    Ok(())
}

fn request(id: &str, args: Value) -> Result<Edit, String> {
    if !otalk::supported(id) {
        return Err("This setting is unavailable.".into());
    }
    let id = id.to_owned();
    Ok(Box::new(move |model| {
        let effect = model.apply(&id, &args)?;
        Ok((effect, model.read(&id).unwrap()))
    }))
}

fn setting(id: &str, args: Value) -> ProviderRun {
    match request(id, args) {
        Ok(edit) => change(edit),
        Err(why) => ProviderRun::unsupported(why),
    }
}

pub(super) fn diagnostics(view: &RexWindow, parent: olo_kit::WindowId) -> ProviderRun {
    let Some(hub) = app_hub() else { return ProviderRun::refused("Open a workspace to view diagnostics.") };
    let snapshot = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get(&view.active_host) else { return ProviderRun::refused("The selected host is no longer available.") };
        report::Snapshot::new(view, &state, host, otalk::current().developer_mode())
    };
    snapshot.open(parent);
    ProviderRun::done(Value::Null)
}

fn pick_theme(mode: olo_theme::ThemeMode, cx: &mut olo_kit::Cx<RexWindow>) -> ProviderRun {
    let current = otalk::current();
    let mode = if current.effective_dark(mode) { olo_theme::ThemeMode::Dark } else { olo_theme::ThemeMode::Light };
    let mut menu = Menu::new("Terminal Colors");
    for color in olo_theme::looks::terminals(olo_theme::looks::DEFAULT, mode) {
        menu = menu.item(color.name, color.id);
    }
    for name in current.custom_names(mode == olo_theme::ThemeMode::Dark) {
        menu = menu.item(name.to_owned(), name.to_owned());
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    let send = std::rc::Rc::new(std::cell::RefCell::new(Some(send)));
    let close = send.clone();
    let center = cx.viewport_size();
    let anchor = Bounds { origin: point(center.width / 2., center.height / 2.), size: olo_kit::size(px(0.), px(0.)) };
    let opened = menu::popup_then(
        cx,
        menu,
        anchor,
        olo_kit::Corner::BottomLeft,
        move |id, _| {
            if let Some(send) = send.borrow_mut().take() {
                let key = if mode == olo_theme::ThemeMode::Dark { "client.setting.themes.dark.palette" } else { "client.setting.themes.light.palette" };
                let _ = send.send(setting(key, json!({"value":id})));
            }
        },
        move |_| {
            close.borrow_mut().take();
        },
    );
    if opened.is_none() {
        return ProviderRun::failed("The terminal colors menu could not open.");
    }
    ProviderRun::pending(async move {
        let selection = receive.await.map_err(|_| "No terminal theme was selected.".to_owned())?;
        selection.finish().await.map_err(|e| e.message)
    })
}

impl RexWindow {
    pub(super) fn preferences_action(&mut self, provider: &str, args: Option<&Value>, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        crate::alternate::profile()?;
        let mode = theme::palette().mode;
        Some(match provider {
            "app.settings" | "client.settings" => match open(None) {
                Ok(()) => ProviderRun::done(Value::Null),
                Err(e) => ProviderRun::failed(e),
            },
            id if id.starts_with("client.setting.") => setting(id, args.cloned().unwrap_or_else(|| json!({}))),
            "terminal.font_increase" | "terminal.font_decrease" | "terminal.font_reset" => {
                let op = match provider {
                    "terminal.font_increase" => json!({"increase":1}),
                    "terminal.font_decrease" => json!({"decrease":1}),
                    _ => json!({"reset":true}),
                };
                setting("client.setting.terminal.typography.size", op)
            }
            "tabs.top" | "tabs.side" => setting("client.setting.interface.toolbar.layout", json!({"value":if provider == "tabs.top" { "above" } else { "left" }})),
            "activity.include_idle" => setting("client.setting.notifications.activity.idle_in_activity", json!({})),
            "client.tab_style.toggle" => change(Box::new(|model| {
                let effect = model.toggle_tabs()?;
                Ok((effect, model.read("client.setting.interface.toolbar.layout").unwrap()))
            })),
            "client.appearance.switch_mode" => {
                let Some(request) = args.and_then(|a| a["mode"].as_str()) else { return Some(ProviderRun::refused("Choose an appearance.")) };
                let request = request.to_owned();
                change(Box::new(move |model| {
                    let next = match request.as_str() {
                        "toggle" if model.effective_dark(mode) => "light",
                        "toggle" => "dark",
                        "light" | "dark" => request.as_str(),
                        _ => return Err("Unknown appearance.".into()),
                    };
                    let effect = model.apply("client.setting.interface.appearance.scheme", &json!({"value":next}))?;
                    Ok((effect, json!(next)))
                }))
            }
            "client.theme.change" => {
                let Some(name) = args.and_then(|a| a["name"].as_str()) else { return Some(pick_theme(mode, cx)) };
                let name = name.to_owned();
                change(Box::new(move |model| Ok((model.change_theme(&name, mode)?, json!(name)))))
            }
            "client.theme.import" => {
                let Some(path) = args.and_then(|a| a["path"].as_str()).map(std::path::PathBuf::from) else { return Some(ProviderRun::refused("Choose a theme file.")) };
                change(Box::new(move |model| Ok((model.import_theme(&path)?, Value::Null))))
            }
            "client.pane_header.reveal" => appearance::Headers::reveal(self, cx),
            "client.notice.dismiss" => {
                if !self.dismiss_notice(cx) {
                    return Some(ProviderRun::refused("There is no notice to dismiss."));
                }
                ProviderRun::done(Value::Null)
            }
            "client.tab.mute" | "client.tab.unread" => self.tab_attention(provider, args),
            "client.sidebar.filter.focus" => self.focus_sidebar_filter(cx),
            "client.sidebar.activity.toggle" | "client.sidebar.activity.by_session" | "client.sidebar.activity.by_priority" | "app.view_activity" => {
                let mut st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                let showing = st.settings.sidebar_mode == SidebarMode::Activity && self.side_pane.showing();
                st.settings.sidebar_mode = if provider == "client.sidebar.activity.toggle" && showing { SidebarMode::Sessions } else { SidebarMode::Activity };
                drop(st);
                if matches!(provider, "client.sidebar.activity.by_priority" | "client.sidebar.activity.by_session") {
                    self.activity_priority = provider == "client.sidebar.activity.by_priority";
                }
                self.side_pane.show_pane();
                broadcast_msg(WinMsg::Redraw);
                ProviderRun::done(Value::Null)
            }
            _ => return None,
        })
    }

    fn focus_sidebar_filter(&mut self, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        let sessions = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).settings.sidebar_mode == SidebarMode::Sessions;
        if sessions && self.session_search_field.is_none() {
            let field = widgets::text_field(cx, |f| f.name("Filter Sidebar").hint("Filter Sidebar"));
            cx.subscribe(&field, |window: &mut RexWindow, event: &TextFieldEvent, cx| {
                if matches!(event, TextFieldEvent::Changed) {
                    window.sidebar_scroll.set_offset(cx, Default::default());
                    cx.invalidate();
                }
            });
            self.session_search_field = Some(field);
        }
        if !sessions && self.activity_search_field.is_none() {
            return ProviderRun::refused("No search field is available.");
        }
        if !self.side_pane.showing() {
            gestures::toggle(self, cx);
            self.side_pane.show_pane();
            let mut st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            st.settings.sidebar_collapsed = false;
            st.settings.save();
        }
        let field = if sessions { &self.session_search_field } else { &self.activity_search_field };
        if let Some(field) = field {
            field.focus(cx);
        }
        cx.invalidate();
        ProviderRun::done(Value::Null)
    }

    pub(super) fn close_session_filter(&mut self, cx: &mut olo_kit::Cx<Self>) {
        self.session_search_field = None;
        self.focus.focus(cx);
        cx.invalidate();
    }

    fn tab_attention(&mut self, provider: &str, args: Option<&Value>) -> ProviderRun {
        let Some((host, session)) = self.resolve_active_session() else { return ProviderRun::refused("Choose a session first.") };
        let id = args.and_then(|a| a["window_id"].as_str());
        let block = args.and_then(|a| a["block_id"].as_str());
        let unread = provider == "client.tab.unread";
        let Some(tab) = target_tab(&session, id, block) else { return ProviderRun::refused("The requested tab or pane is no longer available.") };
        let block = if unread {
            let Some(focused) = block.or_else(|| crate::workspace::focused(tab)) else { return ProviderRun::refused("Choose a pane first.") };
            Some(focused)
        } else {
            None
        };
        let explicit = args.and_then(|a| a[if unread { "unread" } else { "muted" }].as_bool());
        let mut st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let current = st.hosts.get(&host).and_then(|h| h.sessions.get(&session.session_id));
        if !current.is_some_and(|view| view.revision == session.revision && target_tab(view, Some(&tab.window_id), block).is_some()) {
            return ProviderRun::refused("The tab changed before the action ran.");
        }
        let blocks = tab.all_blocks().filter(|b| block.is_none_or(|id| b.block_id == id)).map(|b| {
            let key = BlockKey { host_key: host.clone(), session_id: session.session_id.clone(), block_id: b.block_id.clone() };
            st.blocks.get(&key).cloned().map(|block| (key, block))
        });
        let Some(panes) = blocks.collect::<Option<Vec<_>>>().filter(|v| !v.is_empty()) else { return ProviderRun::refused("The requested pane has closed.") };
        let next = explicit.unwrap_or_else(|| {
            if unread { !panes.iter().any(|(_, b)| b.lock().unwrap_or_else(|e| e.into_inner()).unread) } else { !panes.iter().all(|(_, b)| b.lock().unwrap_or_else(|e| e.into_inner()).muted) }
        });
        if !unread {
            let Some(instance) = st.hosts.get(&host).and_then(crate::attention::instance) else {
                return ProviderRun::refused("Wait for the server identity before muting a tab.");
            };
            if let Err(e) = crate::attention::MutedTab::set(&mut st.settings.muted_tabs, &host, &instance, &session.session_id, &tab.window_id, next) {
                return ProviderRun::refused(e);
            }
            st.settings.save();
        }
        let withdraw = if unread { !next } else { next };
        for (key, block) in &panes {
            let mut pane = block.lock().unwrap_or_else(|e| e.into_inner());
            if unread {
                pane.set_user_unread(next);
            } else {
                pane.muted = next;
            }
            drop(pane);
            if withdraw {
                st.acknowledge_pane(key);
            }
        }
        drop(st);
        if withdraw {
            let mut app = app();
            for (key, _) in panes {
                app.attention.withdraw(key);
            }
        }
        broadcast_msg(WinMsg::Redraw);
        ProviderRun::done(json!(next))
    }
}

pub(crate) fn transferred(moved: &crate::workspace::Transfer) {
    let Some(hub) = app_hub().filter(|_| crate::alternate::profile().is_some()) else { return };
    let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(instance) = state.hosts.get(&moved.host).and_then(crate::attention::instance) else { return };
    let mut changed = false;
    for rule in &mut state.settings.muted_tabs {
        changed |= rule.transfer(&instance, moved);
    }
    if changed {
        state.settings.save();
    }
}

fn target_tab<'a>(session: &'a olo_rex_client::SessionView, id: Option<&str>, block: Option<&str>) -> Option<&'a olo_rex_client::WindowView> {
    if let Some(block) = block {
        let (tab, ..) = session.find_block(block)?;
        return id.is_none_or(|id| id == tab.window_id).then_some(tab);
    }
    match id {
        Some(id) => session.windows.iter().find(|t| t.window_id == id),
        None => session.active_window().or_else(|| session.windows.first()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::{BlockInfo, LayerView, SessionView, WindowView};

    #[test]
    fn unread_targets_focus_unless_the_action_names_a_tab_or_pane() {
        use crate::hub::BlockRuntime;
        use crate::ui::client_tests::Desk;

        let Some(desk) = Desk::open("ui::preferences::tests::unread_targets_focus_unless_the_action_names_a_tab_or_pane") else { return };
        let profile = crate::test_dir::new("rex-unread-client-");
        let _client = crate::HostedRex::prepare(profile.path()).unwrap();
        let session: SessionView = serde_json::from_value(json!({
            "session_id":"s", "revision":1, "active_window_id":"w",
            "windows":[{"window_id":"w", "focused_block_id":"b", "layers":[{
                "kind":"tiled", "layer_id":"tile", "blocks":[{"block_id":"a"},{"block_id":"b"}],
                "layout":{"split":{"split_id":"split","direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}}
            }]}]
        }))
        .unwrap();
        assert_eq!(selected_block(&session), Some("b"));
        let [a, b] = ["a", "b"].map(|id| {
            let pane = Arc::new(Mutex::new(BlockRuntime::new(40, 12, &TerminalTheme::default())));
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
            desk.hub.state.lock().unwrap().blocks.insert(key, pane.clone());
            pane
        });
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Studio".into() });
            host.sessions.insert("s".into(), session);
        }
        olo_kit::lint::drawn(&desk.window, |cx| {
            cx.update_main_view(|_: &mut RexWindow, cx| cx.invalidate()).unwrap();
        });
        let mark = |args: Value| olo_kit::lint::drawn(&desk.window, move |cx| cx.update_main_view(|window: &mut RexWindow, cx| window.run_command("client.tab.unread", Some(args), cx)).unwrap());
        let marks = || {
            olo_kit::lint::drawn(&desk.window, |_| ());
            let sibling = a.lock().unwrap().unread;
            (sibling, b.lock().unwrap().unread)
        };
        assert!(matches!(mark(json!({"block_id":"a","unread":true})), ProviderRun::Ready(Ok(Value::Bool(true)))));
        assert_eq!(marks(), (true, false));
        assert!(matches!(mark(json!({})), ProviderRun::Ready(Ok(Value::Bool(true)))));
        assert_eq!(marks(), (true, true));
        assert!(matches!(mark(json!({"unread":false})), ProviderRun::Ready(Ok(Value::Bool(false)))));
        assert_eq!(marks(), (true, false));
        assert!(matches!(mark(json!({"window_id":"w","unread":false})), ProviderRun::Ready(Ok(Value::Bool(false)))));
        assert_eq!(marks(), (true, false));
        assert!(matches!(mark(json!({"window_id":"w"})), ProviderRun::Ready(Ok(Value::Bool(true)))));
        assert_eq!(marks(), (true, true));
        assert!(matches!(mark(json!({"window_id":"w","block_id":"a","unread":false})), ProviderRun::Ready(Ok(Value::Bool(false)))));
        assert_eq!(marks(), (false, true));
    }

    #[test]
    fn unread_follows_an_explicit_block_and_rejects_an_unrelated_tab() {
        let tab = |id: &str, block: &str| WindowView {
            window_id: id.into(),
            layers: vec![LayerView { blocks: vec![BlockInfo { block_id: block.into(), ..Default::default() }], ..Default::default() }],
            ..Default::default()
        };
        let session = SessionView { active_window_id: Some("one".into()), windows: vec![tab("one", "a"), tab("two", "b")], ..Default::default() };
        assert_eq!(target_tab(&session, None, None).unwrap().window_id, "one");
        assert_eq!(target_tab(&session, None, Some("b")).unwrap().window_id, "two");
        assert!(target_tab(&session, Some("one"), Some("b")).is_none());
        assert!(target_tab(&session, None, Some("gone")).is_none());
    }
}
