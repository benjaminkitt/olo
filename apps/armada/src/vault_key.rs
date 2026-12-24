//! Key Use is chosen independently of tags. Only the Vault service can
//! verify the key and apply its use, sharing and confirmation together.

use super::*;
use olo_armada_proto::{VaultKeyUse, VaultOptions, VaultReleaseRole, VaultSharing};
use olo_kit::widgets::{CheckBox, MenuField, divider_for};

const USES: [VaultKeyUse; 5] =
    [VaultKeyUse::Ssh, VaultKeyUse::Signing(VaultReleaseRole::Ed25519), VaultKeyUse::Signing(VaultReleaseRole::MlDsa87), VaultKeyUse::Signing(VaultReleaseRole::Crx), VaultKeyUse::Inactive];

pub(crate) fn label(kind: VaultKeyUse) -> &'static str {
    match kind {
        VaultKeyUse::Ssh => "SSH",
        VaultKeyUse::Signing(VaultReleaseRole::Ed25519) => olo_kit::tr!("Sign releases (Ed25519)"),
        VaultKeyUse::Signing(VaultReleaseRole::MlDsa87) => olo_kit::tr!("Sign releases (ML-DSA-87)"),
        VaultKeyUse::Signing(VaultReleaseRole::Crx) => olo_kit::tr!("Sign extensions (RSA)"),
        VaultKeyUse::Inactive => olo_kit::tr!("Disabled"),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    Use(usize),
    Share(usize),
    Ask(bool),
}

#[derive(Clone, Copy)]
pub(crate) struct Choice {
    kind: Option<VaultKeyUse>,
    sharing: Option<VaultSharing>,
    ask: bool,
    existing: bool,
    shared: bool,
    original_ask: bool,
}

impl Choice {
    pub(crate) fn new() -> Self {
        Self { kind: None, sharing: Some(VaultSharing::On), ask: true, existing: false, shared: false, original_ask: true }
    }

    /// [`Self::new`], shared or not as the person chose where the host offered no more.
    pub(crate) fn from_shared(shared: bool) -> Self {
        Self { sharing: Some(if shared { VaultSharing::On } else { VaultSharing::Off }), ..Self::new() }
    }

    /// Whether an item is still to be shared once the host offers nothing but that: only one
    /// the person had shared with no end, and whose key had no use that is lost with the
    /// menus (a key for signing would come to be used for SSH).
    pub(crate) fn stays_shared(self) -> bool {
        self.sharing == Some(VaultSharing::On) && matches!(self.kind, None | Some(VaultKeyUse::Ssh))
    }

    pub(crate) fn change(&mut self, change: Change) {
        match change {
            Change::Use(i) => {
                if self.shared {
                    return;
                }
                self.kind = USES.get(i).copied();
                if !self.existing {
                    self.sharing = Some(if matches!(self.kind, Some(VaultKeyUse::Signing(_) | VaultKeyUse::Inactive)) { VaultSharing::Off } else { VaultSharing::On });
                    self.ask = true;
                }
            }
            Change::Share(i) => {
                self.sharing = [VaultSharing::Off, VaultSharing::On, VaultSharing::Hour].get(i).copied();
                self.ask = match self.sharing {
                    None => self.original_ask,
                    Some(VaultSharing::Hour) => false,
                    _ => true,
                };
            }
            Change::Ask(ask) => self.ask = ask,
        }
    }

    pub(crate) fn clear_use(&mut self) {
        self.kind = None;
        self.ask = self.sharing != Some(VaultSharing::Hour);
    }

    pub(crate) fn options(self, tags: Option<Vec<String>>) -> VaultOptions {
        let ask_before_signing = matches!(self.kind, Some(VaultKeyUse::Signing(_))).then_some(self.ask);
        VaultOptions { key_use: self.kind, tags, sharing: self.sharing, ask_before_signing }
    }

    pub(crate) fn controls<V: View>(self, cx: &Cx<V>, send: fn(Change) -> V::Message, divider: f32, enabled: bool, single: bool) -> Element {
        let mut uses: Vec<SharedString> = USES.iter().map(|&kind| label(kind).into()).collect();
        let mut terms = vec![olo_kit::tr!("Not Shared").into(), olo_kit::tr!("Shared").into(), olo_kit::tr!("For 1 Hour").into()];
        if self.existing {
            terms.push(olo_kit::tr!("Keep current sharing").into());
        } else {
            uses.push(olo_kit::tr!("SSH if supported").into());
        }
        let term = match self.sharing {
            Some(VaultSharing::Off) => 0,
            Some(VaultSharing::On) => 1,
            Some(VaultSharing::Hour) => 2,
            _ => 3,
        };
        let selected = USES.iter().position(|&kind| self.kind == Some(kind)).unwrap_or(USES.len());
        let mut controls = div().w_full().flex().flex_col().gap(px(m::TIGHT));
        if !self.existing || self.kind.is_some() {
            controls = controls.child(
                MenuField::new("vault-use", uses, selected)
                    .label("Key Use:")
                    .divider(divider)
                    .enabled(enabled && single && !self.shared)
                    .on_change(cx.msg_with(move |i: &usize| send(Change::Use(*i)))),
            );
        }
        controls = controls.child(MenuField::new("vault-term", terms, term).label("Sharing:").divider(divider).enabled(enabled).on_change(cx.msg_with(move |i: &usize| send(Change::Share(*i)))));
        if matches!(self.kind, Some(VaultKeyUse::Signing(_))) {
            controls = controls.child(div().pl(px(divider)).child(CheckBox::new("Ask Before Signing", self.ask).enabled(enabled).on_toggle(cx.msg_with(move |on: &bool| send(Change::Ask(*on))))));
            controls = controls.child(StringView::new("Signing also needs a grant for the agent’s current run, repository and release tag.").small(true).dim(true).wrap(true));
        }
        if self.shared && self.kind.is_some() {
            controls = controls.child(StringView::new("Stop sharing this item before changing Key Use.").small(true).dim(true).wrap(true));
        }
        controls.into_element()
    }
}

pub(crate) fn tags(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|tag| !tag.is_empty()).map(str::to_owned).collect()
}

struct Editor {
    original: VaultItemSummary,
    choice: Choice,
    tags: Child<TextField>,
    send: olo_kit::Messenger<Msg>,
    generation: u64,
}

#[derive(Clone)]
enum Edit {
    Change(Change),
    Apply,
    Cancel,
}

impl Editor {
    fn open(item: VaultItemSummary, generation: u64, send: olo_kit::Messenger<Msg>) {
        // (Fixed, as every short form is: HACKING, "Windows fit what they show".)
        open_window(WindowOptions { fixed: true, ..WindowOptions::new("Edit Vault Item", 520.0, 1.0).dialog().child().fits_content() }, move |cx| {
            let tags = cx.new_view(|_| TextField::new().name("Tags").hint("Separate tags with commas").with_text(item.tags.join(", ")));
            let choice = Choice {
                original_ask: item.ask_before_signing.unwrap_or(true),
                kind: item.key_use,
                sharing: None,
                ask: item.ask_before_signing.unwrap_or(true),
                existing: true,
                shared: item.share.allows(olo_armada_proto::now_ms()),
            };
            Self { original: item.clone(), tags, choice, generation, send: send.clone() }
        });
    }
}

impl View for Editor {
    type Message = Edit;

    fn message(&mut self, msg: Edit, cx: &mut Cx<Self>) {
        match msg {
            Edit::Change(change) => {
                self.choice.change(change);
                cx.invalidate();
            }
            Edit::Apply => {
                let field = self.tags.read(cx);
                let text = field.text();
                let changed = (text != self.original.tags.join(", ")).then(|| tags(text));
                let mut options = self.choice.options(changed);
                if options.key_use == self.original.key_use {
                    options.key_use = None;
                }
                if options.sharing.is_none() && options.ask_before_signing == self.original.ask_before_signing {
                    options.ask_before_signing = None;
                }
                if options != VaultOptions::default() {
                    self.send.send(Msg::VaultApply(self.generation, Box::new(self.original.clone()), options));
                }
                cx.close_window();
            }
            Edit::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let divider = divider_for(&["Tags:", "Key Use:", "Sharing:"]);
        let body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .child(StringView::new(self.original.title.clone()).bold(true).cut_words(true))
            .child(TextControl::new(cx, &self.tags).label("Tags:").divider(divider))
            .child(self.choice.controls(cx, Edit::Change, divider, true, true))
            .child(button_row().child(Button::new("Cancel").on_click(cx.msg(Edit::Cancel))).child(Button::new("Apply").on_click(cx.msg(Edit::Apply))));
        crate::dialog_csd_wrap(olo_kit::words::tr("Edit Vault Item"), "vault-edit", body.into_element(), cx)
    }
}

impl ArmadaApp {
    pub(crate) fn edit_vault(&mut self, cx: &mut Cx<Self>) {
        let [id] = self.selected_vault_items.as_slice() else { return };
        if self.vault.supports_key_use
            && self.conn.is_some()
            && self.pending_confirm.is_none()
            && self.sheet == InlineSheet::None
            && let Some(item) = self.vault.items.iter().find(|i| &i.item_id == id)
        {
            Editor::open(item.clone(), self.project_generation, cx.messenger());
        }
    }

    pub(crate) fn apply_vault(&mut self, generation: u64, item: VaultItemSummary, options: VaultOptions, cx: &mut Cx<Self>) {
        if generation != self.project_generation || self.active_tree.as_ref() != Some(&item.tree_id) || !self.vault.supports_key_use || !self.vault.items.contains(&item) {
            self.say(olo_kit::tr!("The Vault changed. Open the item again.").into(), true, cx);
            return;
        }
        self.run_daemon_action(Request::VaultEdit { tree_id: item.tree_id, item_ids: vec![item.item_id], options }, "", cx);
    }
}
