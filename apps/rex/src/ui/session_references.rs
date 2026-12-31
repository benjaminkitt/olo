//! The Sessions menu follows the clicked row even when another host is
//! in front. Only a row whose view hasn't arrived needs a round trip.

use super::*;
use crate::hub::SessionRow;

const WAITING: &str = "session.loading_panes";

struct Pending(tokio::task::AbortHandle);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn open(cx: &mut WindowCx, at: Point<Pixels>, window: WinId, host: &str, instance: u64, session: &str) {
    let hub = the_hub();
    let (row, choices) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(row) = SessionRow::capture(&state, host, instance, session) else { return };
        let choices = inventory(&row, &state);
        (row, choices)
    };
    let still_loading = choices.is_none() && row.can_load();
    let mut menu = Menu::new("").item("Rename Session…", "session.rename");
    let references = Arc::new(OnceLock::<ReferenceMenu>::new());
    menu = if still_loading {
        menu.item("Copy Reference", WAITING).enabled(false).detail(olo_kit::words::tr("Loading panes…"))
    } else {
        references.get_or_init(|| choices.unwrap_or_default()).add_to(menu)
    };
    menu = menu.separator().item("End Session", "session.close");
    menu::resolve(std::slice::from_mut(&mut menu), true);

    let selected = references.clone();
    let target = row.clone();
    let popup = menu::context_menu(cx, menu, at, move |cmd, _| {
        if selected.get().is_some_and(|choices| choices.choose(window, cmd)) {
            return;
        }
        if target.current(&hub.state.lock().unwrap_or_else(|e| e.into_inner())).is_none() {
            tell(window, olo_kit::words::tr("The host or its connection changed. Choose the host again."));
            return;
        }
        match cmd {
            "session.close" => workspace_actions::close_target(window, &target.host, &target.session, None, None),
            "session.rename" => {
                if let Some(slot) = wins().map.get(&window) {
                    slot.handle.messenger().send(WinMsg::RenameSession(target.host.clone(), target.session.clone()));
                }
            }
            _ => {}
        }
    });
    let Some(popup) = popup.filter(|_| still_loading) else { return };
    // A reply belongs to this popup alone. Closing it drops Pending,
    // including when the whole workspace closes.
    let answer = popup.handle(cx);
    let task = hub.spawn(async move {
        row.load(hub).await;
        answer.update(move |popup, cx| {
            let choices = inventory(&row, &hub.state.lock().unwrap_or_else(|e| e.into_inner()));
            let failed = choices.is_none();
            let mut ready = references.get_or_init(|| choices.unwrap_or_default()).add_to(Menu::new(""));
            menu::resolve(std::slice::from_mut(&mut ready), true);
            if let Some(item) = ready.items.pop()
                && popup.complete_item(WAITING, item, cx)
                && failed
            {
                tell(window, olo_kit::words::tr("Can’t load panes"));
            }
        });
    });
    popup.update(cx, |_, cx| *cx.window_state::<Option<Pending>>() = Some(Pending(task)));
}

fn inventory(row: &SessionRow, state: &HubState) -> Option<ReferenceMenu> {
    let host = row.current(state)?;
    let view = host.sessions.get(&row.session)?;
    Some(ReferenceMenu::session(state, &row.host, view))
}

fn tell(window: WinId, words: &str) {
    if let Some(slot) = wins().map.get(&window) {
        slot.handle.messenger().send(WinMsg::Said(words.into()));
    }
}

#[cfg(test)]
mod tests;
