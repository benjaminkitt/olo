use std::sync::Arc;

use olo_armada_proto::harness_change::{HarnessChoice, HarnessEffort, HarnessPreview, HarnessSettings, available_efforts};
use olo_armada_proto::{AgentView, CliKind, ProviderConfigInfo, Request, ResponseData};
use olo_kit::widgets::{Button, DEFAULT_RING, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, button_width, divider_for, inline_error};
use olo_kit::{Child, Cx, Element, IntoElement as _, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div, metrics as m, open_window, px, tr};

use crate::{launch_lead_dialog::{effort_label, model_presets}, transport::ArmadaConn};

const TITLE: &str = "Change Harness or Model…";
pub(crate) const OLDER: &str = "This host’s Olo Agent Armada is older. Update it to change an agent’s harness or model.";

pub(crate) struct HarnessDialog {
    conn: Arc<ArmadaConn>,
    agent: AgentView,
    available: Vec<CliKind>,
    cli: usize,
    model: usize,
    effort: HarnessEffort,
    custom: Child<TextField>,
    review: Option<(HarnessChoice, HarnessPreview)>,
    busy: bool,
    error: Option<String>,
}

#[derive(Clone)]
pub(crate) enum Msg {
    Harness(usize),
    Model(usize),
    Effort(HarnessEffort),
    Review,
    Preview(HarnessChoice, Result<HarnessPreview, String>),
    Confirm { restart: bool },
    Changed(Result<(), (String, bool)>),
    Back,
    Cancel,
}

impl HarnessDialog {
    pub(crate) fn open(conn: Arc<ArmadaConn>, agent: AgentView, providers: &[ProviderConfigInfo]) {
        let available: Vec<_> = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi]
            .into_iter().filter(|cli| providers.iter().any(|info| info.cli == *cli && info.cli_available)).collect();
        let footer = ["Back", "Cancel", "At Next Start", "Restart Now"].into_iter().map(|label| button_width(label, false)).sum::<f32>()
            + 3.0 * (m::SPACING + 2.0) + 2.0 * (m::WINDOW_INSET + DEFAULT_RING);
        let opts = WindowOptions { fixed: true, ..WindowOptions::new(TITLE, 544.0_f32.max(footer), 1.0).dialog().child() };
        open_window(opts, move |cx| {
            let cli = available.iter().position(|cli| *cli == agent.cli).unwrap_or(0);
            let custom = cx.new_view(|_| TextField::new().name("Custom Model").hint("As its harness names it"));
            cx.subscribe(&custom, |this: &mut Self, ev: &TextFieldEvent, cx| {
                match ev {
                    TextFieldEvent::Entered if this.review.is_none() => this.message(Msg::Review, cx),
                    TextFieldEvent::Changed if !this.busy && this.review.is_none() => {
                        this.error = None;
                        cx.invalidate();
                    }
                    _ => {}
                }
            });
            let mut dialog = Self { conn, agent, available, cli, model: 0, effort: HarnessEffort::Keep, custom, review: None, busy: false, error: None };
            dialog.pick_entry_model(cx);
            dialog
        });
    }

    fn pick_entry_model(&mut self, cx: &mut Cx<Self>) {
        self.model = 0;
        self.effort = HarnessEffort::Keep;
        let same_harness = self.available.get(self.cli).copied().filter(|cli| *cli == self.agent.cli);
        let model = same_harness.and(self.agent.model.as_deref());
        if let Some(cli) = same_harness {
            self.model = model_presets(cli).iter().position(|(_, value)| *value == model).unwrap_or_else(|| model_presets(cli).len() - 1);
        }
        self.custom.update(cx, |field, cx| field.set_text(model.unwrap_or_default().to_owned(), cx));
    }

    fn selected_model(&self, cli: CliKind, cx: &Cx<Self>) -> Option<String> {
        match model_presets(cli)[self.model].1 {
            Some("") => Some(self.custom.read(cx).text().trim().to_owned()),
            model => model.map(str::to_owned),
        }
    }

    fn preview(&mut self, cx: &mut Cx<Self>) {
        let Some(cli) = self.available.get(self.cli).copied().filter(|_| !self.busy) else { return };
        let model = self.selected_model(cli, cx);
        if model.as_deref() == Some("") {
            self.error = Some(tr!("Enter a model name.").into());
            return;
        }
        let choice = HarnessChoice { cli, model, effort: self.effort };
        self.busy = true;
        self.error = None;
        let ask = Request::AgentHarnessPreview { tree_id: self.agent.tree_id.clone(), handle: self.agent.handle.clone(), choice: choice.clone() };
        let conn = self.conn.clone();
        let tell = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let result = match conn.call(ask) {
                Ok(ResponseData::HarnessPreview(preview)) => Ok(preview),
                Ok(_) => Err(tr!("Unexpected reply from the host.").into()),
                Err(why) => Err(why),
            };
            tell.send(Msg::Preview(choice, result));
        }).detach();
    }

    fn change(&mut self, restart_now: bool, cx: &mut Cx<Self>) {
        let Some((choice, confirmed)) = self.review.clone().filter(|_| !self.busy) else { return };
        self.busy = true;
        self.error = None;
        let ask = Request::AgentHarnessChange { tree_id: self.agent.tree_id.clone(), handle: self.agent.handle.clone(), choice, confirmed, restart_now };
        let conn = self.conn.clone();
        let tell = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let result = match conn.call_reply(ask) {
                Ok(reply) if reply.ok => Ok(()),
                Ok(reply) => Err((reply.error.unwrap_or_else(|| tr!("The daemon refused.").into()), reply.error_code.as_deref() != Some("harness_preview_changed"))),
                Err(_) => Err((tr!("The change’s result is unknown. Check the agent before trying again.").into(), true)),
            };
            tell.send(Msg::Changed(result));
        }).detach();
    }

    fn settings_words(settings: &HarnessSettings) -> String {
        let model = settings.model.as_deref().unwrap_or(tr!("The CLI’s default"));
        let effort = settings.effort.map(|effort| tr!("{} effort", effort.as_str())).unwrap_or_else(|| tr!("default effort").to_owned());
        format!("{} · {model} · {effort}", settings.cli.display_name())
    }

    fn review_body(&self, preview: &HarnessPreview, cx: &mut Cx<Self>) -> Element {
        let different = preview.changes_harness();
        let handle = &self.agent.handle;
        let mut block = div().flex().flex_col().gap(px(m::SPACING)).w_full();
        if different {
            block = block.child(StringView::new(tr!("Change {} to {}?", handle, preview.target.cli.display_name())).bold(true).wrap(true))
                .child(StringView::new(if let Some(model) = &preview.source_reported_model {
                    format!("{} · {model}", preview.source.cli.display_name())
                } else {
                    Self::settings_words(&preview.source)
                }).dim(true).wrap(true))
                .child(StringView::new(Self::settings_words(&preview.target)).wrap(true));
            if preview.running {
                block = block.child(StringView::new(tr!("{} stops now.", handle)).wrap(true));
            }
            block = block.child(StringView::new(tr!("The old conversation stays readable. The new harness starts a new conversation and receives a handover.")).wrap(true));
        } else {
            block = block.child(StringView::new(Self::settings_words(&preview.target)).bold(true).wrap(true));
            block = block.child(StringView::new(if preview.restart_now {
                tr!("Restart now to resume the same conversation, or use the model at the next start.")
            } else {
                tr!("This harness takes the new model at the next start.")
            }).wrap(true));
        }
        for (show, label) in [
            (preview.auto_approve_off, "Auto Approve turns off."),
            (preview.token_pool_off, "Use Token Manager turns off."),
            (preview.account_connectors_off, "Account connectors turn off."),
            (preview.account_connectors_always, "The new harness reads its account’s connectors from its own settings."),
            (preview.removed.provider_account, "The provider account selection will be cleared."),
            (preview.source.effort.is_some() && preview.target.effort.is_none() && self.review.as_ref().is_some_and(|(choice, _)| choice.effort == HarnessEffort::Keep), "The new harness uses its default effort."),
        ] {
            if show {
                block = block.child(StringView::new(label).wrap(true));
            }
        }
        let removed = &preview.removed;
        if let Some(names) = &removed.flags {
            let note = if names.is_empty() {
                tr!("Armada will remove the custom launch arguments.").to_owned()
            } else {
                tr!("Launch options to remove · {}", names.join(", "))
            };
            block = block.child(StringView::new(note).wrap(true));
        }
        if !removed.env.is_empty() {
            block = block.child(StringView::new(tr!("Environment variables to remove · {}", removed.env.join(", "))).wrap(true));
        }
        if removed.allow_rules > 0 {
            block = block.child(StringView::new(tr!("Automatic approval rules to remove · {}", removed.allow_rules)).wrap(true));
        }
        let cancel = Button::new("Cancel").default(true).enabled(!self.busy).on_click(cx.msg(Msg::Cancel)).into_element();
        if self.error.is_some() {
            return block.child(button_row().child(cancel)).into_element();
        }
        let back = Button::new("Back").enabled(!self.busy).on_click(cx.msg(Msg::Back)).into_element();
        let choice = |name, restart| Button::new(name).enabled(!self.busy).on_click(cx.msg(Msg::Confirm { restart })).into_element();
        let mut actions = vec![cancel];
        if different {
            actions.push(choice("Change Harness", false));
        } else {
            actions.push(choice("At Next Start", false));
            if preview.restart_now {
                actions.push(choice("Restart Now", true));
            }
        }
        block.child(
            div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING))
                .child(back).child(button_row().children(actions)),
        ).into_element()
    }

    fn fields(&mut self, cx: &mut Cx<Self>) -> Element {
        let divider = divider_for(&["Harness:", "Model:", "Effort:", "Custom Model"]);
        let select = |id, label, choices: Vec<SharedString>, picked| {
            MenuField::new(id, choices, picked).label(label).divider(divider).width(520.0).enabled(!self.busy)
        };
        let mut block = div().flex().flex_col().gap(px(m::SPACING)).w_full()
            .child(StringView::new(tr!("{} · {}", self.agent.handle, self.agent.cli.display_name())).bold(true).wrap(true));
        if let Some(&cli) = self.available.get(self.cli) {
            let harnesses = self.available.iter().map(|cli| SharedString::from(cli.display_name())).collect();
            let models = model_presets(cli).iter().map(|(label, _)| SharedString::from(*label)).collect();
            // Model changes can move Max to a different row or remove the
            // selected level. Keep the level by name while it is available.
            let model = self.selected_model(cli, cx);
            let mut options = vec![("Keep If Available", HarnessEffort::Keep), ("Default", HarnessEffort::Default)];
            options.extend(available_efforts(cli, model.as_deref()).map(|level| (effort_label(level), HarnessEffort::Set(level))));
            let picked = options.iter().position(|(_, level)| *level == self.effort).unwrap_or(0);
            self.effort = options[picked].1;
            let efforts = options.iter().map(|(label, _)| SharedString::from(*label)).collect();
            block = block.child(select("change-harness", "Harness:", harnesses, self.cli).on_change(cx.msg_with(|i: &usize| Msg::Harness(*i))))
                .child(select("change-model", "Model:", models, self.model).on_change(cx.msg_with(|i: &usize| Msg::Model(*i))));
            if model_presets(cli)[self.model].1 == Some("") {
                block = block.child(TextControl::new(cx, &self.custom).label("Custom Model").divider(divider));
            }
            block = block.child(select("change-effort", "Effort:", efforts, picked).on_change(cx.msg_with(move |i: &usize| Msg::Effort(options[*i].1))));
        } else {
            block = block.child(StringView::new("No coding harness is available on this host.").wrap(true));
        }
        block.child(button_row()
            .child(Button::new("Cancel").enabled(!self.busy).on_click(cx.msg(Msg::Cancel)))
            .child(Button::new("Next").default(true).enabled(!self.busy && !self.available.is_empty()).on_click(cx.msg(Msg::Review))))
            .into_element()
    }
}

impl View for HarnessDialog {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Harness(i) if !self.busy => { self.cli = i; self.pick_entry_model(cx); self.error = None; }
            Msg::Model(i) if !self.busy => { self.model = i; self.error = None; }
            Msg::Effort(i) if !self.busy => { self.effort = i; self.error = None; }
            Msg::Review => self.preview(cx),
            Msg::Preview(choice, result) => {
                self.busy = false;
                match result {
                    Ok(preview) => self.review = Some((choice, preview)),
                    Err(why) => self.error = Some(why),
                }
            }
            Msg::Confirm { restart } => self.change(restart, cx),
            Msg::Changed(Ok(())) => cx.close_window(),
            Msg::Changed(Err((why, keep))) => {
                self.busy = false;
                self.error = Some(why);
                if !keep {
                    self.review = None;
                }
            }
            Msg::Back if !self.busy => { self.review = None; self.error = None; }
            Msg::Cancel if !self.busy => cx.close_window(),
            _ => {}
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let part = match &self.review {
            Some((_, preview)) => self.review_body(preview, cx),
            None => self.fields(cx),
        };
        let mut body = div().flex().flex_col().w_full().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
        if let Some(error) = &self.error {
            body = body.child(inline_error(error.clone()));
        }
        if self.busy {
            body = body.child(StringView::new(if self.review.is_some() { "Saving…" } else { "Reading the agent’s settings…" }).dim(true));
        }
        body.child(part).into_element()
    }
}
