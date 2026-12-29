//! A saved panel is a document, with no authority to talk to its former Rex session.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use olo_kit::file_panel::{self, FilePanel, PanelResult};

fn bytes(doc: &Document, mode: Mode, state: Value) -> Result<Vec<u8>> {
    let mode = match mode {
        Mode::Form => "form",
        Mode::Approval => "approval",
        Mode::Panel => "panel",
    };
    let assets = doc.assets.iter().map(|(name, bytes)| (name, STANDARD.encode(bytes))).collect::<BTreeMap<_, _>>();
    let text = serde_json::to_string(&json!({"op":"open","mode":mode,"source":doc.source,"assets":assets,"saved":state}))?;
    // Never save a document that the same client could not open.
    request::parse(&text)?;
    Ok(text.into_bytes())
}

pub(super) fn choose(panel: &Weak<Panel>, revision: u64, state: Value, cx: &mut olo_kit::WindowCx) {
    let Some(panel) = panel.upgrade() else { return };
    let (doc, handle) = {
        let inner = panel.inner.lock().unwrap();
        let Some((_, doc)) = inner.current.as_ref().filter(|(rev, _)| *rev == revision) else {
            return;
        };
        let Some(handle) = inner.handle.clone() else {
            return;
        };
        (doc.clone(), handle)
    };
    let mode = panel.mode;
    let Some(dir) = olo_xdg::home_dir() else {
        handle.notice("No home folder is available.".into());
        return;
    };
    let picker = FilePanel::save(dir, "Panel.otpanel");
    let failed = handle.clone();
    let opened = file_panel::show_here(cx, "Save a Copy…", picker, move |answer| {
        let PanelResult::Chosen(path) = answer.result else {
            return;
        };
        // Keep the local destination and errors out of the answer channel.
        let failed = handle.clone();
        if std::thread::Builder::new()
            .name("Save Rex panel".into())
            .spawn(move || {
                let result = || -> Result<()> {
                    ensure!(path.extension().is_some_and(|e| e == "otpanel"), "Use the .otpanel extension.");
                    let data = bytes(&doc, mode, state)?;
                    crate::profile::export(&path, &data)
                };
                handle.notice(match result() {
                    Ok(()) => "Saved a copy of this panel.".into(),
                    Err(e) => format!("Couldn’t save a copy. {e}"),
                });
            })
            .is_err()
        {
            failed.notice("Couldn’t start saving the panel.".into());
        }
    });
    if opened.is_none() {
        failed.notice("Couldn’t open the Save window.".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_saved_panel_opens_with_its_fields_without_a_return_address() -> Result<()> {
        let doc = Document { source: "app Review {}".into(), assets: BTreeMap::new() };
        let saved = json!({"title":"Night build","confirm":false});
        let encoded = bytes(&doc, Mode::Form, saved.clone())?;
        let value: Value = serde_json::from_slice(&encoded)?;
        assert!(value.get("panel").is_none() && value.get("session").is_none());
        let Request::Open { source, mode, assets, saved: state } = request::parse(std::str::from_utf8(&encoded)?)? else { panic!() };
        assert!(assets.is_empty());
        assert_eq!(source, doc.source);
        assert_eq!(mode, Mode::Form);
        assert_eq!(state, Some(saved));
        Ok(())
    }
}
