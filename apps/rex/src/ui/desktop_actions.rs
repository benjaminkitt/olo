//! Only the installed client can request these native sheets. A layer
//! receives the step name after it has mounted a workspace.

use super::*;

mod pairing;

pub(super) fn refresh_devices() {
    pairing::refresh();
}

impl RexWindow {
    pub(super) fn desktop_action(&mut self, provider: &str, _args: Option<&Value>, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        crate::alternate::profile()?;
        if self.role != WinRole::Workspace {
            return None;
        }
        match provider {
            "pane.link.copy" => Some(match files::activation::current_pane_link(self) {
                Ok(link) => windows::copy(link),
                Err(message) => ProviderRun::refused(message),
            }),
            "client.toolbar.reveal" => Some(self.reveal_toolbar(cx)),
            "app.pair_device" | "client.pair_device" => Some(pairing::open()),
            "client.onboarding" | "client.agents.setup" => {
                let step = if provider == "client.agents.setup" { "integrations" } else { self.presentation.guide.entry() };
                if self.presentation.waiting.as_ref().is_some_and(|(_, sender)| !sender.is_closed()) {
                    return Some(ProviderRun::refused("Finish opening the previous page first."));
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.presentation.waiting = Some((step, tx));
                cx.emit(format!("setup:{step}"));
                Some(ProviderRun::pending(async move {
                    tokio::time::timeout(Duration::from_secs(5), rx)
                        .await
                        .map_err(|_| "The setup page did not open.".to_owned())?
                        .map_err(|_| "The workspace closed before setup appeared.".to_owned())?;
                    Ok(json!({"step":step}))
                }))
            }
            _ => None,
        }
    }
}
