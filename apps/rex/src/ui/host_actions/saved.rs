//! Links can identify a saved desktop record. They cannot supply an
//! address, account, grant or command to use with it.

use super::*;
use olo_protocol::RexHost;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum HostAction {
    Edit,
    Connect,
}

impl HostAction {
    fn operation(self) -> Operation {
        match self {
            Self::Edit => Operation::Switch,
            Self::Connect => Operation::Connect,
        }
    }

    fn capture(self, state: &HubState, id: &str) -> Result<Choice, String> {
        if !(1..=256).contains(&id.len()) || matches!(id, "." | ".." | "local") || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b":._~-".contains(&b)) {
            return Err(GONE.into());
        }
        let host = state.hosts.get(id).filter(|h| !h.is_local && h.key == id).ok_or(GONE)?;
        let choice = Choice::capture(state, id, self.operation()).ok_or(GONE)?;
        let original = choice.original.as_deref().ok_or(GONE)?;
        let readable = |s: &str| !s.is_empty() && s.len() <= 1024 && !s.contains(olo_kit::links::hidden_in_link);
        if !readable(original) || !readable(&choice.address) || !readable(&choice.label) || crate::hub::routes::validate(original).is_err() {
            return Err(GONE.into());
        }
        if self == Self::Connect && (host.awaiting_connection() || (choice.address != original && choice.preferred.is_none())) {
            return Err(GONE.into());
        }
        Ok(choice)
    }

    fn question(self, choice: &Choice, saved: &RexHost) -> (&'static str, String, &'static str) {
        match self {
            Self::Edit => ("Edit Host", olo_kit::tr!("Open the saved connection settings for “{}” ({}) at {}?", choice.label, choice.key, saved.endpoint.trim()), "Edit Host"),
            Self::Connect if saved.endpoint.trim() == choice.address => ("Connect to Host", olo_kit::tr!("Connect to “{}” ({}) at {}?", choice.label, choice.key, choice.address), "Connect"),
            Self::Connect => ("Connect to Host", olo_kit::tr!("Connect to “{}” ({}) at {}? The saved address is {}.", choice.label, choice.key, choice.address, saved.endpoint.trim()), "Connect"),
        }
    }
}

fn desktop_record<'a>(hosts: &'a [RexHost], choice: &Choice) -> Result<&'a RexHost, String> {
    let mut records = hosts.iter().filter(|h| h.id == choice.key);
    let record = records.next().ok_or(GONE)?;
    let label = if record.label.trim().is_empty() { &record.endpoint } else { &record.label };
    if records.next().is_some() || record.moved_to.is_some() || choice.original.as_deref() != Some(record.endpoint.trim()) || label != &choice.label {
        return Err(GONE.into());
    }
    Ok(record)
}

pub(super) async fn read_record(choice: &Choice) -> Result<RexHost, String> {
    let choice = choice.clone();
    tokio::task::spawn_blocking(move || {
        let desktop = olo_kit::settings::current().ok_or(GONE)?;
        desktop_record(&desktop.rex.hosts, &choice).cloned()
    })
    .await
    .map_err(|_| GONE)?
}

fn still_authorized(state: &HubState, choice: &Choice, action: HostAction, saved: &RexHost) -> Result<(), String> {
    choice.check(state, action.operation())?;
    if state.settings.host_policies.get(&choice.key) != Some(&crate::shared::policy(saved.grants)) {
        return Err(GONE.into());
    }
    Ok(())
}

async fn open_editor(choice: Choice, saved: RexHost, screen: Option<sign_in::Screen>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        if sign_in::screen() != screen || !sign_in::available() {
            return Err(GONE.into());
        }
        still_authorized(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), &choice, HostAction::Edit, &saved)?;
        windows::preferences("rex", Some(format!("saved-host:{}", choice.key)))
    })
    .await
    .map_err(|_| GONE)?
}

pub(in crate::ui) fn edit(key: &str) -> ProviderRun {
    let screen = sign_in::screen();
    let choice = HostAction::Edit.capture(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), key);
    ProviderRun::pending(async move {
        let choice = choice?;
        let saved = read_record(&choice).await?;
        open_editor(choice, saved, screen).await?;
        Ok(Value::Null)
    })
}

pub(in crate::ui) async fn activate(window: WinId, id: &str, action: HostAction) -> Result<(), String> {
    let hub = the_hub();
    let screen = sign_in::screen();
    let choice = action.capture(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), id)?;
    let saved = read_record(&choice).await?;
    let current = |active: bool| {
        wins().map.get(&window).is_some_and(|w| w.role == WinRole::Workspace && w.selection.pinned.is_none() && (!active || w.selection.active)) && screen == sign_in::screen() && sign_in::available()
    };
    if !current(true) {
        return Err(GONE.into());
    }
    still_authorized(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), &choice, action, &saved)?;
    if action == HostAction::Connect {
        hub.validate_connection(&choice.address)?;
    }
    let (title, message, verb) = action.question(&choice, &saved);
    // The launcher displays an error for a failed activation. Closing the
    // question is a successful dismissal, with no further action.
    if !approved(window, &Permit::default(), title, &message, verb).await? {
        return Ok(());
    }
    if read_record(&choice).await? != saved || !current(false) {
        return Err(GONE.into());
    }
    match action {
        HostAction::Edit => open_editor(choice, saved, screen).await,
        HostAction::Connect => {
            // Recheck the local device policy, plugin and chosen route. The
            // connection task performs its usual checks again before dialing.
            hub.validate_connection(&choice.address)?;
            hub.connect_host_checked(id, |state| still_authorized(state, &choice, action, &saved))?;
            connected(id, choice.instance, None).await.map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory() -> (HubState, RexHost) {
        let record = RexHost { id: "host:studio".into(), label: "Studio".into(), endpoint: "ssh://alice@studio".into(), ..Default::default() };
        let mut state = HubState::test_empty();
        crate::shared::apply(&olo_protocol::RexSettings { hosts: vec![record.clone()], ..Default::default() }, &mut state.settings);
        let mut host = crate::hub::HostRuntime::test_connected(&record.id, Default::default());
        host.endpoint_raw.clone_from(&record.endpoint);
        host.label.clone_from(&record.label);
        host.conn_state = HostConnState::Disconnected;
        state.hosts.insert(record.id.clone(), host);
        (state, record)
    }

    #[test]
    fn a_link_cannot_retarget_a_connection_or_use_a_display_name() {
        let (mut state, saved) = inventory();
        let connect = HostAction::Connect;
        assert!(connect.capture(&state, "Studio").is_err());
        let choice = connect.capture(&state, &saved.id).unwrap();
        assert!(still_authorized(&state, &choice, connect, &saved).is_ok());
        let prompt = connect.question(&choice, &saved).1;
        assert!(prompt.contains(&saved.id) && prompt.contains(&saved.endpoint));
        let mut moved = saved.clone();
        moved.moved_to = Some("host:elsewhere".into());
        assert!(desktop_record(&[moved], &choice).is_err());
        assert!(desktop_record(&[saved.clone(), saved.clone()], &choice).is_err());
        let mut renamed = saved.clone();
        renamed.label = "Office".into();
        assert!(desktop_record(&[renamed], &choice).is_err());
        let mut redirected = saved.clone();
        redirected.endpoint = "ssh://bob@studio".into();
        assert!(desktop_record(&[redirected], &choice).is_err());
        let mut changed = saved.clone();
        changed.grants.ssh_keys = true;
        assert!(still_authorized(&state, &choice, connect, &changed).is_err());
        state.hosts.get_mut(&saved.id).unwrap().endpoint_raw = "ssh://bob@studio".into();
        assert!(still_authorized(&state, &choice, connect, &saved).is_err());
        assert!(connect.capture(&state, &saved.id).is_err());
        state.settings.saved_hosts.clear();
        assert!(HostAction::Edit.capture(&state, &saved.id).is_err());
    }
}
