use std::sync::Arc;

use olo_armada_proto::harness_change::{HandoverChoice, HandoverPreview, HarnessChoice, HarnessEffort, HarnessPreview, HarnessSettings, available_efforts};
use olo_armada_proto::{AgentView, CliKind, ProviderConfigInfo, Request, ResponseData};
use olo_kit::widgets::{Button, DEFAULT_RING, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, button_width, divider_for, inline_error, inline_warning};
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
    review_error: Option<ChangeError>,
    preview_changed_error: Option<String>,
    handover: HandoverChoice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChangeError {
    Refused,
    Recheck,
    Saved,
    PreviewChanged,
}

#[derive(Clone)]
pub(crate) enum Msg {
    Harness(usize),
    Model(usize),
    Effort(HarnessEffort),
    Review,
    Preview(HarnessChoice, Result<Box<HarnessPreview>, String>),
    Confirm { restart: bool },
    Handover(HandoverChoice),
    Changed(Result<(), (String, ChangeError)>),
    Reloaded(Result<Box<AgentView>, String>),
    Back,
    Cancel,
}

fn dialog_options() -> WindowOptions {
    let footer =
        ["Back", "Cancel", "At Next Start", "Restart Now"].into_iter().map(|label| button_width(label, false)).sum::<f32>() + 3.0 * (m::SPACING + 2.0) + 2.0 * (m::WINDOW_INSET + DEFAULT_RING);
    WindowOptions { fixed: true, ..WindowOptions::new(TITLE, 544.0_f32.max(footer), 1.0).dialog().child() }
}

impl HarnessDialog {
    pub(crate) fn open(conn: Arc<ArmadaConn>, agent: AgentView, providers: &[ProviderConfigInfo]) {
        let available: Vec<_> = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi]
            .into_iter().filter(|cli| providers.iter().any(|info| info.cli == *cli && info.cli_available)).collect();
        let opts = dialog_options();
        open_window(opts, move |cx| {
            let cli = available.iter().position(|cli| *cli == agent.cli).unwrap_or(0);
            let custom = cx.new_view(|_| TextField::new().name("Custom Model").hint("As its harness names it"));
            cx.subscribe(&custom, |this: &mut Self, ev: &TextFieldEvent, cx| match ev {
                TextFieldEvent::Entered if this.review.is_none() => this.message(Msg::Review, cx),
                TextFieldEvent::Changed if !this.busy && this.review.is_none() => {
                    this.error = None;
                    cx.invalidate();
                }
                _ => {}
            });
            let mut dialog = Self {
                conn,
                agent,
                available,
                cli,
                model: 0,
                effort: HarnessEffort::Keep,
                custom,
                review: None,
                busy: false,
                error: None,
                review_error: None,
                preview_changed_error: None,
                handover: HandoverChoice::Fresh,
            };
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
                Ok(ResponseData::HarnessPreview(preview)) => Ok(Box::new(preview)),
                Ok(_) => Err(tr!("Unexpected reply from the host.").into()),
                Err(why) => Err(why),
            };
            tell.send(Msg::Preview(choice, result));
        }).detach();
    }

    fn change(&mut self, restart_now: bool, cx: &mut Cx<Self>) {
        let Some((choice, confirmed)) = self.review.clone().filter(|_| !self.busy && self.review_error.is_none_or(|error| error == ChangeError::Refused)) else { return };
        self.busy = true;
        self.error = None;
        self.review_error = None;
        let handover = confirmed.handover.as_ref().map(|_| self.handover);
        let known_precommit = confirmed.handover.is_some() || !confirmed.changes_harness();
        let handle = self.agent.handle.clone();
        let ask = Request::harness_change(self.agent.tree_id.clone(), handle.clone(), choice, confirmed, restart_now, handover);
        let choosing = matches!(ask, Request::AgentHarnessChangeWithHandover { .. });
        let conn = self.conn.clone();
        let tell = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let result = match conn.call_reply(ask) {
                Ok(reply) if reply.ok => Ok(()),
                Ok(reply) => {
                    let code = reply.error_code.as_deref();
                    let legacy_saved = reply.error.as_deref().is_some_and(|words| words.starts_with("The new settings were saved.") || words.starts_with(&format!("{handle}'s harness was changed.")));
                    let kind = match code {
                        Some("harness_change_saved") => ChangeError::Saved,
                        _ if legacy_saved => ChangeError::Recheck,
                        Some("harness_preview_changed") => ChangeError::PreviewChanged,
                        Some("not_its_conversation" | "handover_transcript" | "cli_missing") if known_precommit => ChangeError::Refused,
                        Some(
                            "conversation_to_choose"
                            | "handover_waiting"
                            | "handover_choice"
                            | "harness_next_start"
                            | "launch_restriction"
                            | "launch_model_flag"
                            | "effort_unavailable"
                            | "fork_read_only",
                        ) => ChangeError::Refused,
                        _ => ChangeError::Recheck,
                    };
                    let words = if choosing && code == Some("invalid_json") && reply.error.as_deref().is_some_and(|why| why.contains("unknown variant")) {
                        olo_kit::words::tr(OLDER).into()
                    } else if kind == ChangeError::Refused && (code == Some("conversation_to_choose") || reply.error.as_deref().is_some_and(|words| words.contains("oa session use"))) {
                        tr!("Armada couldn’t confirm which conversation {} is in. Choose it in Advanced… ▸ Conversation, then try again.", handle)
                    } else {
                        reply.error.unwrap_or_else(|| tr!("The daemon refused.").into())
                    };
                    Err((words, kind))
                }
                Err(_) => Err((tr!("The change’s result is unknown. Check the agent before trying again.").into(), ChangeError::Recheck)),
            };
            tell.send(Msg::Changed(result));
        }).detach();
    }

    fn reload_agent(&mut self, cx: &mut Cx<Self>) {
        self.busy = true;
        let conn = self.conn.clone();
        let tell = cx.messenger();
        let agent_id = self.agent.agent_id.clone();
        let ask = Request::AgentList { tree_id: Some(self.agent.tree_id.clone()), tag: None, include_screens: false };
        olo_kit::app_kit::pool::run(move || {
            let result = match conn.call(ask) {
                Ok(ResponseData::Agents(agents)) => agents.into_iter().find(|agent| agent.agent_id == agent_id).map(Box::new).ok_or_else(|| tr!("The agent is no longer there.").into()),
                Ok(_) => Err(tr!("Unexpected reply from the host.").into()),
                Err(why) => Err(why),
            };
            tell.send(Msg::Reloaded(result));
        })
        .detach();
    }

    fn settings_words(settings: &HarnessSettings) -> String {
        let model = settings.model.as_deref().unwrap_or(tr!("The CLI’s default"));
        let effort = settings.effort.map(|effort| tr!("{} effort", effort.as_str())).unwrap_or_else(|| tr!("default effort").to_owned());
        format!("{} · {model} · {effort}", settings.cli.display_name())
    }

    fn handover_body(&self, offered: &HandoverPreview, source: CliKind, cx: &mut Cx<Self>) -> Element {
        let recorded = offered.readable_id(HandoverChoice::Recorded);
        let reported = offered.readable_id(HandoverChoice::Reported);
        if recorded.is_none() && reported.is_none() {
            let words = if offered.had_conversation {
                tr!("No readable transcript was found for the old conversation. The new harness starts without it, and reminders are kept.")
            } else {
                tr!("The new harness starts a new conversation. Reminders are kept.")
            };
            return StringView::new(words).wrap(true).into_element();
        }
        if !offered.unsure {
            return StringView::new(tr!("The old conversation stays readable. The new harness starts a new conversation and receives a handover.")).wrap(true).into_element();
        }
        let prefix = |id: &str| id.chars().take(8).collect::<String>();
        let shared = recorded.zip(reported).is_some_and(|(a, b)| prefix(a) == prefix(b));
        let shown_id = |id: &str| if shared { id.to_owned() } else { prefix(id) };
        let mut choices = vec![(HandoverChoice::Fresh, SharedString::from(tr!("No Conversation")))];
        if let Some(id) = recorded {
            choices.push((HandoverChoice::Recorded, SharedString::from(tr!("Recorded Conversation · {}", shown_id(id)))));
        }
        if let Some(id) = reported {
            choices.push((HandoverChoice::Reported, SharedString::from(tr!("Reported Conversation · {}", shown_id(id)))));
        }
        let picked = choices.iter().position(|(choice, _)| *choice == self.handover).unwrap_or(0);
        let labels = choices.iter().map(|(_, label)| label.clone()).collect();
        let divider = divider_for(&["Handover:"]);
        let menu = MenuField::new("change-handover", labels, picked)
            .label("Handover:")
            .divider(divider)
            .width(520.0)
            .enabled(!self.busy && self.review_error.is_none_or(|kind| kind == ChangeError::Refused))
            .on_change(cx.msg_with(move |i: &usize| Msg::Handover(choices[*i].0)));
        let hint = match (self.handover, offered.readable_id(self.handover)) {
            (HandoverChoice::Recorded, Some(id)) => tr!("The new harness receives the conversation Armada recorded for {}: {}. Reminders are kept.", self.agent.handle, id),
            (HandoverChoice::Reported, Some(id)) => tr!("The new harness receives the conversation {} says it is in: {}. Reminders are kept.", source.display_name(), id),
            _ => tr!("{} starts without the old conversation. Its reminders are kept.", self.agent.handle),
        };
        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(m::SPACING))
            .child(StringView::new(tr!("The new harness starts a new conversation.")).wrap(true))
            .child(inline_warning(tr!("Armada couldn’t confirm which conversation {} is in.", self.agent.handle)))
            .child(div().flex().flex_col().w_full().gap(px(m::TIGHT)).child(menu).child(div().w_full().pl(px(divider)).child(StringView::new(hint).dim(true).wrap(true))))
            .into_element()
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
            block = block.child(if let Some(handover) = &preview.handover {
                self.handover_body(handover, preview.source.cli, cx)
            } else {
                StringView::new(tr!("The old conversation stays readable. The new harness starts a new conversation and receives a handover.")).wrap(true).into_element()
            });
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
        let back = Button::new("Back").enabled(!self.busy).on_click(cx.msg(Msg::Back)).into_element();
        if matches!(self.review_error, Some(ChangeError::Recheck | ChangeError::PreviewChanged | ChangeError::Saved)) {
            let close = Button::new("Close").default(true).enabled(!self.busy).on_click(cx.msg(Msg::Cancel));
            if self.review_error == Some(ChangeError::Saved) {
                return block.child(button_row().child(close)).into_element();
            }
            return block.child(div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).child(back).child(button_row().child(close))).into_element();
        }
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
                    Ok(preview) if preview.agent_id == self.agent.agent_id => {
                        self.handover = preview.handover.as_ref().map_or(HandoverChoice::Fresh, HandoverPreview::default_choice);
                        self.review_error = None;
                        self.review = Some((choice, *preview));
                    }
                    Ok(_) => {
                        self.review = None;
                        self.error = Some(tr!("The agent is no longer there.").into());
                    }
                    Err(why) => self.error = Some(why),
                }
            }
            Msg::Handover(choice) if !self.busy && self.review_error.is_none_or(|error| error == ChangeError::Refused) => self.handover = choice,
            Msg::Confirm { restart } => self.change(restart, cx),
            Msg::Changed(Ok(())) => cx.close_window(),
            Msg::Changed(Err((why, kind))) => {
                self.busy = false;
                self.preview_changed_error = (kind == ChangeError::PreviewChanged).then(|| why.clone());
                self.error = Some(why);
                self.review_error = Some(kind);
                if kind == ChangeError::PreviewChanged {
                    self.reload_agent(cx);
                }
            }
            Msg::Reloaded(result) => {
                self.busy = false;
                match result {
                    Ok(agent) => {
                        self.agent = *agent;
                        self.review = None;
                        if self.review_error == Some(ChangeError::PreviewChanged) {
                            self.error = self.preview_changed_error.take();
                        } else {
                            self.cli = self.available.iter().position(|cli| *cli == self.agent.cli).unwrap_or(0);
                            self.pick_entry_model(cx);
                            self.error = None;
                        }
                        self.review_error = None;
                    }
                    Err(why) => {
                        self.error = Some(why);
                        if self.review_error != Some(ChangeError::PreviewChanged) {
                            self.review_error = Some(ChangeError::Recheck);
                        }
                    }
                }
            }
            Msg::Back if !self.busy => match self.review_error {
                Some(ChangeError::Recheck | ChangeError::PreviewChanged) => self.reload_agent(cx),
                Some(ChangeError::Saved) => {}
                _ => {
                    self.review = None;
                    self.error = None;
                    self.review_error = None;
                }
            },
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
            body = body.child(StringView::new(if self.review.is_some() && self.review_error.is_none() { "Saving…" } else { "Reading the agent’s settings…" }).dim(true));
        }
        body.child(part).into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::ask;

    fn fixture(cx: &mut Cx<HarnessDialog>, case: &str) -> HarnessDialog {
        use olo_armada_proto::harness_change::HandoverCandidate;
        let agent: AgentView = serde_json::from_value(serde_json::json!({
            "agent_id": "fixture", "handle": "lead", "tree_id": "site", "cli": CliKind::Antigravity, "cwd": "/fixture",
            "state": olo_armada_proto::AgentState::Working, "updated_at": 0
        }))
        .unwrap();
        let conn = Arc::new(ArmadaConn::LocalUnix {
            sock_path: crate::test_dir::nowhere(),
            user: olo_armada_proto::UserIdentity { handle: "dana".into(), display_name: "Dana".into(), email: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: std::time::Duration::from_secs(1),
        });
        let custom = cx.new_view(|_| TextField::new());
        let choice = HarnessChoice { cli: CliKind::Claude, model: Some("claude-opus-5-6".into()), effort: HarnessEffort::Keep };
        let recorded = HandoverCandidate { id: "1e31ab82-7818-4212-883c-09de63e093a9".into(), readable: case != "missing" };
        let reported =
            HandoverCandidate { id: if case == "same-prefix" { "1e31ab82-ac43-46c4-8dcd-3e8544dd3230" } else { "5ba4d9f4-ac43-46c4-8dcd-3e8544dd3230" }.into(), readable: case != "missing" };
        let preview = HarnessPreview {
            agent_id: agent.agent_id.clone(),
            source: HarnessSettings { cli: agent.cli, model: Some("gemini-4-neon".into()), effort: Some(olo_armada_proto::Effort::XHigh) },
            source_reported_model: None,
            target: HarnessSettings { cli: choice.cli, model: choice.model.clone(), effort: Some(olo_armada_proto::Effort::XHigh) },
            running: true,
            restart_now: false,
            auto_approve_off: false,
            token_pool_off: false,
            account_connectors_off: false,
            account_connectors_always: false,
            removed: Default::default(),
            handover: (case != "refused").then_some(HandoverPreview { recorded: Some(recorded), reported: Some(reported), unsure: true, had_conversation: true }),
        };
        let (error, review_error) = match case {
            "refused" => (Some(tr!("Armada couldn’t confirm which conversation {} is in. Choose it in Advanced… ▸ Conversation, then try again.", agent.handle)), Some(ChangeError::Refused)),
            "unknown" => (Some(tr!("The change’s result is unknown. Check the agent before trying again.").into()), Some(ChangeError::Recheck)),
            "saved" => (Some("The new harness could not start.".into()), Some(ChangeError::Saved)),
            _ => (None, None),
        };
        HarnessDialog {
            conn,
            agent,
            available: vec![CliKind::Antigravity, CliKind::Claude],
            cli: 1,
            model: 0,
            effort: HarnessEffort::Keep,
            custom,
            review: Some((choice, preview)),
            busy: false,
            error,
            review_error,
            preview_changed_error: None,
            handover: if matches!(case, "reported" | "same-prefix") { HandoverChoice::Reported } else { HandoverChoice::Fresh },
        }
    }

    #[test]
    fn ui_lint_harness_change_review() {
        let mut lint = olo_kit::lint::Lint::new();
        for case in ["unsure", "reported", "same-prefix", "missing", "refused", "unknown", "saved"] {
            let findings = lint.window(&dialog_options(), move |cx| fixture(cx, case));
            assert!(findings.is_empty(), "{case}: {findings:?}");
        }
    }

    #[test]
    #[ignore = "pictures in a private tsession"]
    fn harness_change_capture() {
        let case = std::env::var("OLO_HARNESS_REVIEW_CAPTURE").expect("capture case");
        assert!(matches!(case.as_str(), "unsure" | "reported" | "missing" | "refused" | "unknown"));
        assert!(std::env::var("OLO_TEST_DESKTOP").is_ok_and(|name| name.starts_with("harness-review-")));
        assert!(std::env::var_os("OLO_TEST_DESKTOP_ID").is_some());
        crate::assets::register_bundled();
        olo_kit::run("application/x-vnd.olo-armada-harness-review", move |_| {
            open_window(dialog_options(), move |cx| fixture(cx, &case));
        });
    }

    #[test]
    fn harness_fix1_review_choice_and_recheck_go_through_the_host() {
        use crate::projects::test_host::{WAIT, serve};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("harness-review");
        let sock = dir.join("d.sock");
        let refreshed: AgentView = serde_json::from_value(serde_json::json!({
            "agent_id": "fixture", "handle": "lead", "tree_id": "site", "cli": CliKind::Claude,
            "model": "new-model", "cwd": "/fixture", "state": olo_armada_proto::AgentState::Stopped, "updated_at": 2
        }))
        .unwrap();
        let asked = serve(&sock, move |request| match request {
            Request::AgentHarnessChangeWithHandover { .. } => Err(("conversation_to_choose".into(), "Choose with oa session use site lead recorded".into())),
            Request::AgentList { .. } => Ok(ResponseData::Agents(vec![refreshed.clone()])),
            other => panic!("unexpected {other:?}"),
        });
        let window = open_window(dialog_options(), move |cx| {
            let mut view = fixture(cx, "unsure");
            view.conn = Arc::new(ArmadaConn::LocalUnix {
                sock_path: sock,
                user: olo_armada_proto::UserIdentity { handle: "dana".into(), display_name: "Dana".into(), email: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
                next_id: Default::default(),
                wait: WAIT,
            });
            view
        });
        ask(&window, |dialog, cx| dialog.message(Msg::Handover(HandoverChoice::Reported), cx));
        assert!(asked.try_recv().is_err(), "changing the menu contacted the host");
        ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: false }, cx));
        let request = asked.recv_timeout(WAIT).unwrap();
        assert!(matches!(request, Request::AgentHarnessChangeWithHandover { handover: HandoverChoice::Reported, .. }), "{request:?}");
        #[derive(serde::Deserialize)]
        #[serde(tag = "method", content = "params", rename_all = "snake_case")]
        enum OldRequest {
            AgentHarnessChange {
                #[serde(rename = "tree_id")]
                _tree_id: String,
            },
        }
        assert!(serde_json::from_value::<OldRequest>(serde_json::to_value(request).unwrap()).is_err(), "an older host would accept the confirmation");
        let until = std::time::Instant::now() + WAIT;
        loop {
            if let Some(error) = ask(&window, |dialog, _| dialog.error.clone()) {
                assert!(error.contains("Advanced… ▸ Conversation") && !error.contains("oa session use"), "{error}");
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let has = |name: &str| olo_kit::lint::nodes(&window).iter().any(|node| node.name.as_deref() == Some(name) && node.enabled);
        assert!(has("Back") && has("Change Harness") && has("Cancel"));
        ask(&window, |dialog, cx| dialog.message(Msg::Changed(Err(("The change’s result is unknown.".into(), ChangeError::Recheck))), cx));
        assert!(has("Back") && has("Close") && !has("Change Harness"));
        ask(&window, |dialog, cx| dialog.message(Msg::Back, cx));
        assert!(matches!(asked.recv_timeout(WAIT).unwrap(), Request::AgentList { tree_id: Some(ref tree), .. } if tree == "site"));
        let until = std::time::Instant::now() + WAIT;
        loop {
            if ask(&window, |dialog, _| dialog.review.is_none()) {
                let state = ask(&window, |dialog, _| (dialog.agent.cli, dialog.agent.model.clone()));
                assert_eq!(state, (CliKind::Claude, Some("new-model".into())));
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        window.close();
    }

    #[test]
    fn harness_change_review_error_still_has_back() {
        let _lint = olo_kit::lint::Lint::new();
        let agent: AgentView = serde_json::from_value(serde_json::json!({
            "agent_id": "fixture", "handle": "lead", "tree_id": "site", "cli": CliKind::Antigravity, "cwd": "/fixture", "state": olo_armada_proto::AgentState::Stopped, "updated_at": 0
        }))
        .unwrap();
        let conn = Arc::new(ArmadaConn::LocalUnix {
            sock_path: crate::test_dir::nowhere(),
            user: olo_armada_proto::UserIdentity { handle: "dana".into(), display_name: "Dana".into(), email: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: std::time::Duration::from_secs(1),
        });
        let window = open_window(WindowOptions::new(TITLE, 600.0, 440.0), move |cx| {
            let custom = cx.new_view(|_| TextField::new());
            let choice = HarnessChoice { cli: CliKind::Claude, model: None, effort: HarnessEffort::Default };
            let preview = HarnessPreview {
                agent_id: agent.agent_id.clone(),
                source: HarnessSettings { cli: agent.cli, model: None, effort: None },
                source_reported_model: None,
                target: HarnessSettings { cli: choice.cli, model: None, effort: None },
                running: false,
                restart_now: false,
                auto_approve_off: false,
                token_pool_off: false,
                account_connectors_off: false,
                account_connectors_always: false,
                removed: Default::default(),
                handover: None,
            };
            HarnessDialog {
                conn,
                agent,
                available: vec![CliKind::Antigravity, CliKind::Claude],
                cli: 1,
                model: 0,
                effort: HarnessEffort::Default,
                custom,
                review: Some((choice, preview)),
                busy: false,
                error: None,
                review_error: None,
                preview_changed_error: None,
                handover: HandoverChoice::Fresh,
            }
        });
        ask(&window, |dialog, cx| dialog.message(Msg::Changed(Err(("The host refused.".into(), ChangeError::Refused))), cx));
        let nodes = olo_kit::lint::nodes(&window);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Back") && n.enabled));
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Cancel") && n.enabled));
        window.close();
    }
    #[test]
    fn harness_fix1_preview_cannot_replace_another_agents_handle() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open_window(dialog_options(), |cx| fixture(cx, "unsure"));
        ask(&window, |dialog, cx| {
            let (choice, mut preview) = dialog.review.take().unwrap();
            preview.agent_id = "replacement".into();
            dialog.message(Msg::Preview(choice, Ok(Box::new(preview))), cx);
        });
        assert!(ask(&window, |dialog, _| dialog.review.is_none() && dialog.error.is_some()));
        assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Change Harness") && n.enabled));
        window.close();
    }

    fn test_conn(sock: std::path::PathBuf) -> Arc<ArmadaConn> {
        Arc::new(ArmadaConn::LocalUnix {
            sock_path: sock,
            user: olo_armada_proto::UserIdentity { handle: "dana".into(), display_name: "Dana".into(), email: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: crate::projects::test_host::WAIT,
        })
    }

    #[test]
    fn harness_fix1_changed_preview_keeps_the_picked_settings() {
        use crate::projects::test_host::{WAIT, serve};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("harness-refresh");
        let sock = dir.join("d.sock");
        let refreshed: AgentView = serde_json::from_value(serde_json::json!({
            "agent_id":"fixture", "handle":"lead", "tree_id":"site", "cli":CliKind::Antigravity, "model":"changed-source",
            "cwd":"/fixture","state":olo_armada_proto::AgentState::Stopped,"updated_at":2
        }))
        .unwrap();
        let _asked = serve(&sock, move |request| match request {
            Request::AgentList { .. } => Ok(ResponseData::Agents(vec![refreshed.clone()])),
            _ => Err(("harness_preview_changed".into(), "Review the change again.".into())),
        });
        let window = open_window(dialog_options(), move |cx| {
            let mut dialog = fixture(cx, "unsure");
            dialog.conn = test_conn(sock);
            dialog.cli = 1;
            dialog.model = model_presets(CliKind::Claude).len() - 1;
            dialog.effort = HarnessEffort::Default;
            dialog.custom.update(cx, |field, cx| field.set_text("my-chosen-model", cx));
            dialog
        });
        let chosen = ask(&window, |dialog, cx| (dialog.cli, dialog.model, dialog.effort, dialog.custom.read(cx).text().to_owned()));
        ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: false }, cx));
        let until = std::time::Instant::now() + WAIT;
        loop {
            if ask(&window, |dialog, _| !dialog.busy && dialog.review.is_none()) {
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let actual = ask(&window, |dialog, cx| (dialog.cli, dialog.model, dialog.effort, dialog.custom.read(cx).text().to_owned()));
        assert_eq!(actual, chosen);
        assert_eq!(ask(&window, |dialog, _| dialog.agent.model.clone()).as_deref(), Some("changed-source"));
        window.close();
    }

    #[test]
    fn harness_fix3_changed_preview_keeps_picks_after_failed_reload() {
        use crate::projects::test_host::{WAIT, serve};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("harness-refresh");
        let sock = dir.join("d.sock");
        let refreshed: AgentView = serde_json::from_value(serde_json::json!({
            "agent_id":"fixture", "handle":"lead", "tree_id":"site", "cli":CliKind::Antigravity, "model":"changed-source",
            "cwd":"/fixture","state":olo_armada_proto::AgentState::Stopped,"updated_at":2
        }))
        .unwrap();
        let failed = std::sync::atomic::AtomicBool::new(false);
        let _asked = serve(&sock, move |request| match request {
            Request::AgentList { .. } if !failed.swap(true, std::sync::atomic::Ordering::SeqCst) => Err(("unavailable".into(), "unavailable".into())),
            Request::AgentList { .. } => Ok(ResponseData::Agents(vec![refreshed.clone()])),
            _ => Err(("harness_preview_changed".into(), "Review the change again.".into())),
        });
        let window = open_window(dialog_options(), move |cx| {
            let mut dialog = fixture(cx, "unsure");
            dialog.conn = test_conn(sock);
            dialog.cli = 1;
            dialog.model = model_presets(CliKind::Claude).len() - 1;
            dialog.effort = HarnessEffort::Default;
            dialog.custom.update(cx, |field, cx| field.set_text("my-chosen-model", cx));
            dialog
        });
        let chosen = ask(&window, |dialog, cx| (dialog.cli, dialog.model, dialog.effort, dialog.custom.read(cx).text().to_owned()));
        ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: false }, cx));
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, |dialog, _| dialog.busy) {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(ask(&window, |dialog, _| dialog.review.is_some()));
        ask(&window, |dialog, cx| dialog.message(Msg::Back, cx));
        loop {
            if ask(&window, |dialog, _| !dialog.busy && dialog.review.is_none()) {
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let actual = ask(&window, |dialog, cx| (dialog.cli, dialog.model, dialog.effort, dialog.custom.read(cx).text().to_owned()));
        assert_eq!(actual, chosen);
        assert_eq!(ask(&window, |dialog, _| dialog.agent.model.clone()).as_deref(), Some("changed-source"));
        assert_eq!(ask(&window, |dialog, _| dialog.error.clone()).as_deref(), Some("Review the change again."));
        window.close();
    }

    #[test]
    fn harness_fix1_old_host_cli_missing_is_not_retryable() {
        use crate::projects::test_host::{WAIT, serve};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("harness-old");
        let sock = dir.join("d.sock");
        let _asked = serve(&sock, |_| Err(("cli_missing".into(), "Claude Code is not installed.".into())));
        let window = open_window(dialog_options(), move |cx| {
            let mut dialog = fixture(cx, "refused");
            dialog.error = None;
            dialog.review_error = None;
            dialog.conn = test_conn(sock);
            dialog
        });
        ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: false }, cx));
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, |dialog, _| dialog.busy) {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(ask(&window, |dialog, _| dialog.review_error), Some(ChangeError::Recheck));
        assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Change Harness") && n.enabled));
        window.close();
    }

    #[test]
    fn harness_fix1_saved_change_preserves_the_daemons_sentence() {
        use crate::projects::test_host::{WAIT, serve};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("harness-saved");
        let sock = dir.join("d.sock");
        let words = "The new settings were saved. lead is stopped: choose with oa session use site lead ID.";
        let _asked = serve(&sock, move |_| Err(("harness_change_saved".into(), words.into())));
        let window = open_window(dialog_options(), move |cx| {
            let mut dialog = fixture(cx, "unsure");
            dialog.conn = test_conn(sock);
            dialog
        });
        ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: false }, cx));
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, |dialog, _| dialog.busy) {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(ask(&window, |dialog, _| dialog.error.clone()).as_deref(), Some(words));
        assert_eq!(ask(&window, |dialog, _| dialog.review_error), Some(ChangeError::Saved));
        window.close();
    }

    #[test]
    fn restart_now_explains_a_conversation_choice_unless_the_host_already_saved_the_settings() {
        use crate::projects::test_host::serve;
        let _lint = olo_kit::lint::Lint::new();
        let saved = "The new settings were saved. lead is stopped: choose with oa session use site lead ID.";
        for (words, kind) in [("Choose with oa session use site lead ID.", ChangeError::Refused), (saved, ChangeError::Recheck)] {
            let dir = crate::test_dir::TestDir::new("harness-old-restart");
            let sock = dir.join("d.sock");
            let _asked = serve(&sock, move |_| Err(("conversation_to_choose".into(), words.into())));
            let window = open_window(dialog_options(), move |cx| {
                let mut dialog = fixture(cx, "refused");
                dialog.error = None;
                dialog.review_error = None;
                dialog.conn = test_conn(sock);
                let (choice, preview) = dialog.review.as_mut().unwrap();
                choice.cli = CliKind::Codex;
                preview.source.cli = CliKind::Codex;
                preview.target.cli = CliKind::Codex;
                preview.restart_now = true;
                dialog
            });
            ask(&window, |dialog, cx| dialog.message(Msg::Confirm { restart: true }, cx));
            olo_kit::lint::until_drawn(&window, "the host's answer to Restart Now", |dialog, _| !dialog.busy);
            let (why, error) = ask(&window, |dialog, _| (dialog.review_error, dialog.error.clone().unwrap()));
            assert_eq!(why, Some(kind));
            if kind == ChangeError::Refused {
                assert!(error.contains("Advanced… ▸ Conversation") && !error.contains("oa session use"), "{error}");
            } else {
                assert_eq!(error, saved);
            }
            window.close();
        }
    }
}
