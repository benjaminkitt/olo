//! Adding an item to a project's Vault by hand: what it is called, a username and a password
//! (a secure field: bullets on the screen, and nothing an agent reads of the window), and
//! where it signs in. A current service can also keep the item private.

use std::sync::Arc;

use olo_armada_proto::{Request, ResponseData, VaultFieldPayload, VaultItemSummary};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window, px,
    widgets::{Button, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};

use crate::vault_tab::VaultReach;

/// How a request reaches the host (the app's connection's `call`).
pub type Caller = Arc<dyn Fn(Request) -> Result<ResponseData, String> + Send + Sync>;

/// Told the item once the host has it.
pub type OnAdded = Arc<dyn Fn(VaultItemSummary) + Send + Sync>;

pub struct VaultAddDialog {
    call: Caller,
    tree_id: String,
    /// Who will use what is added, as the host says.
    reach: VaultReach,
    choice: Option<crate::vault_key::Choice>,
    tags: Child<TextField>,
    title: Child<TextField>,
    username: Child<TextField>,
    password: Child<TextField>,
    url: Child<TextField>,
    adding: bool,
    error: Option<String>,
    on_added: OnAdded,
}

#[derive(Clone)]
pub enum VaultAddMsg {
    Policy(crate::vault_key::Change),
    Changed,
    Add,
    Added(Result<Box<VaultItemSummary>, String>),
    Cancel,
}

impl VaultAddDialog {
    pub fn options() -> WindowOptions {
        // (Its height its content's: the least given is less than any form needs. Fixed: it
        // holds fields and words only, so it follows them both ways and is as short again
        // once its error goes. Fitted alone, it grew and stayed grown.)
        WindowOptions { fixed: true, ..WindowOptions::new("Add to the Vault", 460.0, 120.0).dialog().child() }
    }

    pub fn open(call: Caller, tree_id: String, reach: VaultReach, on_added: OnAdded) {
        open_window(Self::options(), move |cx| Self::new(call, tree_id, reach, on_added, cx));
    }

    pub(crate) fn new(call: Caller, tree_id: String, reach: VaultReach, on_added: OnAdded, cx: &mut Cx<Self>) -> Self {
        let title = cx.new_view(|_| TextField::new().name("Title").hint("What to call it"));
        let username = cx.new_view(|_| TextField::new().name("Username"));
        let password = cx.new_view(|_| TextField::new().name("Password").password(true));
        let url = cx.new_view(|_| TextField::new().name("URL").hint("Where it signs in (optional)"));
        let choice = (reach == VaultReach::Keys).then(crate::vault_key::Choice::new);
        let tags = cx.new_view(|_| TextField::new().name("Tags").hint("Separate tags with commas"));
        for field in [&title, &username, &password, &url, &tags] {
            cx.subscribe(field, |this, ev: &TextFieldEvent, cx| match ev {
                TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(VaultAddMsg::Changed, cx),
                TextFieldEvent::Entered => this.message(VaultAddMsg::Add, cx),
            });
        }
        title.focus(cx);
        Self { call, tree_id, reach, choice, tags, title, username, password, url, adding: false, error: None, on_added }
    }

    /// What Add sends for what is typed, or what is missing. (The password is moved into
    /// its field, which forgets it when it is dropped, and is printed only as its length.)
    pub(crate) fn request(&self, cx: &mut Cx<Self>) -> Result<Request, &'static str> {
        let title = self.title.read(cx).text().trim().to_owned();
        if title.is_empty() {
            return Err(olo_kit::words::tr("Give the item a title."));
        }
        let username = self.username.read(cx).text().trim().to_owned();
        let password = self.password.read(cx).text().to_owned();
        let url = self.url.read(cx).text().trim().to_owned();
        let mut fields = Vec::new();
        if !username.is_empty() {
            fields.push(VaultFieldPayload { key: "username".into(), label: "Username".into(), value: username.clone(), secret: false, section: None, kind: None });
        }
        if !password.is_empty() {
            fields.push(VaultFieldPayload { key: "password".into(), label: "Password".into(), value: password, secret: true, section: None, kind: None });
        }
        if fields.is_empty() {
            return Err(olo_kit::words::tr("Enter a username, a password, or both."));
        }
        let item = olo_armada_proto::VaultPrivateImport {
            tree_id: self.tree_id.clone(),
            title,
            category: "LOGIN".into(),
            url: (!url.is_empty()).then_some(url),
            username: (!username.is_empty()).then_some(username),
            source_op_ref: None,
            fields,
        };
        Ok(if let Some(choice) = self.choice {
            let tags = crate::vault_key::tags(self.tags.read(cx).text());
            Request::VaultPut { item, options: choice.options(Some(tags)) }
        } else {
            item.request(true)
        })
    }

    fn add(&mut self, cx: &mut Cx<Self>) {
        if self.adding {
            return;
        }
        let request = match self.request(cx) {
            Ok(request) => request,
            Err(missing) => {
                self.error = Some(missing.to_owned());
                cx.invalidate();
                return;
            }
        };
        self.adding = true;
        self.error = None;
        let (call, messenger) = (self.call.clone(), cx.messenger());
        olo_kit::app_kit::pool::run(move || {
            let added = match call(request) {
                Ok(ResponseData::VaultItem(summary)) => Ok(Box::new(summary)),
                Ok(_) => Err(olo_kit::words::tr("The host answered something else than the item.").to_owned()),
                Err(why) => Err(why),
            };
            messenger.send(VaultAddMsg::Added(added));
        })
        .detach();
        cx.invalidate();
    }

    fn forget_password(&self, cx: &mut Cx<Self>) {
        self.password.update(cx, |field, cx| field.clear_secret(cx));
    }
}

impl View for VaultAddDialog {
    type Message = VaultAddMsg;

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.forget_password(cx);
    }

    fn message(&mut self, msg: VaultAddMsg, cx: &mut Cx<Self>) {
        match msg {
            VaultAddMsg::Policy(change) => {
                if let Some(choice) = &mut self.choice {
                    choice.change(change);
                    self.error = None;
                    cx.invalidate();
                }
            }
            VaultAddMsg::Changed => {
                // (What was missing is said until something is typed.)
                self.error = None;
                cx.invalidate();
            }
            VaultAddMsg::Add => self.add(cx),
            VaultAddMsg::Added(Ok(summary)) => {
                self.adding = false;
                (self.on_added)(*summary);
                self.forget_password(cx);
                cx.close_window();
            }
            VaultAddMsg::Added(Err(why)) => {
                self.adding = false;
                self.error = Some(why);
                cx.invalidate();
            }
            VaultAddMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let password = if self.choice.is_some() { "Password or key:" } else { "Password:" };
        let div_x = divider_for(&["Title:", "Username:", password, "URL:", "Tags:", "Key Use:", "Sharing:"]);
        let titled = !self.title.read(cx).text().trim().is_empty();
        let fields = div()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .w_full()
            .child(TextControl::new(cx, &self.title).label("Title:").divider(div_x))
            .child(TextControl::new(cx, &self.username).label("Username:").divider(div_x))
            .child(TextControl::new(cx, &self.password).label(password).divider(div_x))
            .child(TextControl::new(cx, &self.url).label("URL:").divider(div_x));
        // (Whose it will be, said before anything is typed, as the host has it.)
        let mut col = div().w_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).on_window_key_down(cx.listener(|_: &mut Self, e: &olo_kit::KeyDownEvent, cx| {
            if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && !e.is_held {
                cx.stop_propagation();
                cx.send(VaultAddMsg::Cancel);
            }
        }));
        if let Some(said) = self.reach.adding() {
            col = col.child(StringView::new(said).wrap(true));
        }
        let mut col = col.child(fields);
        if let Some(choice) = self.choice {
            col = col.child(TextControl::new(cx, &self.tags).label("Tags:").divider(div_x)).child(choice.controls(cx, VaultAddMsg::Policy, div_x, !self.adding, true));
        }
        if let Some(why) = &self.error {
            col = col.child(inline_error(why.clone()));
        }
        let buttons = button_row()
            .child(Button::new("Cancel").on_click(cx.msg(VaultAddMsg::Cancel)))
            .child(Button::new(if self.adding { "Adding…" } else { "Add Item" }).default(true).enabled(titled && !self.adding).on_click(cx.msg(VaultAddMsg::Add)));
        crate::dialog_csd_wrap(olo_kit::words::tr("Add to the Vault"), "vault-add-border", col.child(buttons).into_element(), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

    #[test]
    fn escape_cancels_add_to_the_vault_without_submitting_the_item() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let (sent, asked) = std::sync::mpsc::channel();
        let window = open_window(VaultAddDialog::options(), move |cx| {
            let call: Caller = Arc::new(move |_| {
                let _ = sent.send(());
                Err("unexpected submission".into())
            });
            VaultAddDialog::new(call, "website".into(), VaultReach::Project, Arc::new(|_| {}), cx)
        });
        ask(&window, |d, cx| {
            d.title.update(cx, |f, cx| f.set_text("Draft", cx));
            d.username.update(cx, |f, cx| f.set_text("dana", cx));
            d.username.focus(cx);
            cx.invalidate();
        });
        olo_kit::lint::settle(&window);
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        assert_eq!(asked.recv_timeout(std::time::Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected), "Escape should close the draft");
    }

    /// A password typed into Add goes to the host in the item's password field, and is in
    /// nothing else: not in what agents read of the window (a password field gave its text
    /// to an agent's tree once), nor in the request as a log or a debug print says it.
    #[test]
    fn a_typed_password_is_sent_and_in_no_tree_or_print() {
        const TYPED: &str = "correct-horse-7491";
        let mut lint = olo_kit::lint::Lint::new();
        let (sent, asked) = std::sync::mpsc::channel();
        let nodes = lint.tree_after(
            &VaultAddDialog::options(),
            |cx| {
                let call: Caller = Arc::new(|_| Err("not sent by this test".to_owned()));
                VaultAddDialog::new(call, "website".into(), VaultReach::Project, Arc::new(|_| {}), cx)
            },
            move |dialog, cx| {
                dialog.title.update(cx, |f, cx| f.set_text("Staging admin", cx));
                dialog.username.update(cx, |f, cx| f.set_text("qa@example.com", cx));
                dialog.password.update(cx, |f, cx| f.set_text(TYPED, cx));
                let _ = sent.send(dialog.request(cx));
                cx.invalidate();
            },
        );
        let read = format!("{nodes:?}");
        assert!(read.contains("qa@example.com"), "the tree read wasn't the form's");
        assert!(!read.contains(TYPED), "the typed password is in what agents read of the window");
        let request = asked.recv().unwrap().expect("a titled item with a password wasn't asked for");
        assert!(!format!("{request:?}").contains(TYPED), "the request, printed, holds the password");
        let Request::VaultImport { fields, source_op_ref, .. } = &request else { panic!("{request:?}") };
        assert!(fields.iter().any(|f| f.key == "password" && f.secret && f.value == TYPED), "the password typed isn't what is sent");
        assert!(source_op_ref.is_none());
    }

    /// Who will use what a person adds is said as the host has it. An older host's word on a
    /// project's Vault (as its daemon sends it: no `shared_with_project`) has every sentence
    /// say its lead alone uses it, Add itself among them, and none say every agent: there an
    /// item is the lead's, and this app can't share it, so a person believing "every agent"
    /// waited for a builder that never got the password. A host since says every agent.
    #[test]
    fn what_is_added_is_said_to_be_the_leads_on_an_older_host_and_every_agents_since() {
        let older = r#"{"tree_id":"website","owner_handle":"lead","scope_agent":null,"items":[],"grants":[],"lead_synced_screens":[]}"#;
        let since = r#"{"tree_id":"website","owner_handle":"","items":[],"shared_with_project":true}"#;
        for (snapshot, says, never) in [(older, "only this project’s lead", "every agent"), (since, "every agent of this project", "this project’s lead")] {
            let reach = VaultReach::of(&serde_json::from_str(snapshot).unwrap());
            let mut lint = olo_kit::lint::Lint::new();
            let nodes = lint.tree_after(
                &VaultAddDialog::options(),
                move |cx| {
                    let call: Caller = Arc::new(|_| Err("not sent by this test".to_owned()));
                    VaultAddDialog::new(call, "website".into(), reach, Arc::new(|_| {}), cx)
                },
                |_, cx| cx.invalidate(),
            );
            let add = format!("{nodes:?}");
            let item: VaultItemSummary = serde_json::from_value(serde_json::json!({
                "item_id": "fixture", "tree_id": "website", "title": "Staging admin", "category": "LOGIN", "created_by": "dana", "created_at": 0, "updated_at": 0,
            })).unwrap();
            let said = [add.as_str(), reach.empty(), reach.importing(), &reach.landed(&item, false), &reach.landed(&item, true)];
            for words in said {
                assert!(words.to_lowercase().contains(says), "{snapshot}: doesn’t say “{says}”: {words}");
            }
            for words in said.into_iter().chain([reach.screens(), reach.filling(), reach.nothing_to_fill()]).chain(reach.listed()) {
                assert!(!words.to_lowercase().contains(never), "{snapshot}: says “{never}”: {words}");
            }
        }
    }

    /// What Add says is missing reads in the person's language: no title, and a title with
    /// neither a username nor a password. (Fault: the second was English in a German
    /// dialog.) Run alone, in a process of its own, with German chosen.
    #[test]
    fn what_add_says_is_missing_reads_in_german() {
        if !crate::projects::test_host::alone_in("de", "vault_add_dialog::tests::what_add_says_is_missing_reads_in_german") {
            return;
        }
        // (The lint's setting up finds Olo's words.)
        let mut lint = olo_kit::lint::Lint::new();
        assert_eq!(olo_kit::words::tr("working"), "arbeitet", "not in German: no German catalog in Olo's data?");
        for (title, wanted) in [("", "Geben Sie dem Objekt einen Titel."), ("Staging admin", "Geben Sie einen Benutzernamen, ein Passwort oder beides ein.")] {
            let nodes = lint.tree_after(
                &VaultAddDialog::options(),
                |cx| VaultAddDialog::new(Arc::new(|_| Err("not sent".into())), "website".into(), VaultReach::Project, Arc::new(|_| {}), cx),
                move |dialog, cx| {
                    dialog.title.update(cx, |f, cx| f.set_text(title, cx));
                    dialog.message(VaultAddMsg::Add, cx);
                },
            );
            let errors: Vec<_> = nodes.iter().filter(|n| n.role == "Error").filter_map(|n| n.name.as_deref()).collect();
            assert_eq!(errors, [wanted], "titled {title:?}");
        }
    }

    #[test]
    fn only_the_hour_preset_starts_with_ask_off_for_a_signing_key() {
        use crate::vault_key::Change;
        use olo_armada_proto::{VaultKeyUse, VaultReleaseRole, VaultSharing};
        let mut lint = olo_kit::lint::Lint::new();
        let (tx, rx) = std::sync::mpsc::channel();
        lint.tree_after(
            &VaultAddDialog::options(),
            |cx| VaultAddDialog::new(Arc::new(|_| Err("not sent".into())), "site".into(), VaultReach::Keys, Arc::new(|_| {}), cx),
            move |dialog, cx| {
                dialog.title.update(cx, |f, cx| f.set_text("Release", cx));
                dialog.password.update(cx, |f, cx| f.set_text("fixture", cx));
                dialog.tags.update(cx, |f, cx| f.set_text("ssh, build", cx));
                for change in [Change::Use(1), Change::Share(2), Change::Ask(true), Change::Share(1)] {
                    dialog.message(VaultAddMsg::Policy(change), cx);
                    let Request::VaultPut { options, .. } = dialog.request(cx).unwrap() else { panic!() };
                    tx.send(options).unwrap();
                }
            },
        );
        for (share, ask) in [(VaultSharing::Off, true), (VaultSharing::Hour, false), (VaultSharing::Hour, true), (VaultSharing::On, true)] {
            let options = rx.recv_timeout(HANG_GUARD).unwrap();
            assert_eq!(options.sharing, Some(share));
            assert_eq!(options.key_use, Some(VaultKeyUse::Signing(VaultReleaseRole::Ed25519)));
            assert_eq!(options.ask_before_signing, Some(ask));
            assert_eq!(options.tags.unwrap(), ["ssh", "build"]);
        }
    }
}
