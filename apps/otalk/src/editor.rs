//! A native editor can request a review without receiving a grant. Only
//! the profile owner can record a decision from the protected dialog.

use crate::{
    broker::{self, Broker},
    permission::{Review, Selection, caller_name, operation_label},
    preview,
    profile::Profile,
};
use anyhow::{Context, Result, ensure};
use olo_kit::tr;
use otalk_kit::{ChangeRequest, Permission, TrustedHost};
use std::{collections::BTreeMap, sync::Arc};

pub struct Editor {
    pub owner: Arc<Broker>,
    pub profile: Profile,
    pub app: String,
}

fn screen(started: serde_json::Value) -> Result<String> {
    Ok(started["screen"].as_str().context("The comparison has no screen.")?.to_string())
}

impl TrustedHost for Editor {
    fn compare(&self, draft: &str) -> Result<String> {
        screen(preview::start(&self.profile, &self.app, draft)?)
    }

    fn compare_reviewed(&self, reply: &otalk_tools::requests::CheckedReply, token: &otalk_tools::requests::ReviewToken, cancel: otalk_check::StopFlag) -> Result<String> {
        screen(preview::start_with_review(&self.profile, &self.app, &reply.draft, Some((reply, token)), cancel)?)
    }

    fn review_example(&self) -> Result<otalk_check::Fixture> {
        preview::example(&self.profile, &self.app)
    }

    fn stop_preview(&self, screen: &str) -> Result<()> {
        match preview::stop(&self.profile, screen) {
            Ok(_) => Ok(()),
            Err(e) if olo_screen_pane::screens::says_controlled(&e.to_string()) => {
                anyhow::bail!(tr!("If Agent Screens has control, choose “Stop Controlling” and try again."))
            }
            Err(e) => anyhow::bail!(tr!("Couldn’t close the preview. {}", e)),
        }
    }

    fn permissions(&self) -> Result<Vec<Permission>> {
        let draft = broker::load(&self.profile, &self.app, false)?;
        let source = draft.effective()?;
        let program = otalk_tools::compile(&self.profile.registry(), &draft)?;
        if program.needs.is_empty() {
            return Ok(Vec::new());
        }
        let revision = draft.expected.as_deref().context("Review the installed version of this app.")?;
        let choices = self.owner.access_choices(&self.app, revision)?;
        let uses = source.layer_uses(&program);
        let mut result = vec![];
        for (index, need) in program.needs.iter().enumerate() {
            let owner = source.layer_at(need.at.start as usize).unwrap_or_default();
            let action = operation_label(&need.access);
            let key = need.access.to_string();
            let mut add = |layer: &str| -> Result<()> {
                let mut label = if layer.is_empty() { action.clone() } else { format!("{layer} · {action}") };
                let saved = choices.iter().find(|p| p.scope.caller.is_empty() && p.scope.layer == layer && p.operation == key);
                if saved.is_some_and(|p| p.limited.is_none() && p.always) {
                    label.push_str(" · ");
                    label.push_str(tr!("Always allowed"));
                }
                let can_revoke = !self.owner.scoped_permissions() || saved.is_some_and(|p| p.active);
                let operation = serde_json::to_string(&(&draft.expected, index + 1, layer))?;
                result.push(Permission { operation, label, detail: None, can_revoke });
                Ok(())
            };
            add(owner)?;
            for &(layer, op) in &uses {
                if *op == need.access && owner != layer {
                    add(layer)?;
                }
            }
        }
        // Append previous requests from other apps. Only the installed
        // revision that made the request can use its decision.
        let registry = self.profile.registry();
        let mut callers = BTreeMap::new();
        for choice in choices {
            let scope = choice.scope;
            let Some((caller, expected)) = scope.caller.split_once('@') else { continue };
            let Some(receipt) = callers.entry(caller.to_owned()).or_insert_with(|| registry.status(caller).ok()) else { continue };
            if !receipt.installed || !receipt.enabled || receipt.revision != expected || !receipt.dependencies.contains_key(&self.app) {
                continue;
            }
            if !scope.layer.is_empty() && !source.order.contains(&scope.layer) {
                continue;
            }
            let Some(index) = program.needs.iter().position(|n| n.access.to_string() == choice.operation) else { continue };
            // Keep active choices revocable. A past request only belongs
            // in the picker if the same layer still uses the operation.
            let need = &program.needs[index];
            if !choice.active && scope.layer != source.layer_at(need.at.start as usize).unwrap_or_default() && !uses.contains(&(scope.layer.as_str(), &need.access)) {
                continue;
            }
            let mut parts = vec![tr!("On behalf of “{}”", caller_name(&receipt.name, caller))];
            if !scope.layer.is_empty() {
                parts.push(tr!("Layer “{}”", scope.layer));
            }
            parts.push(operation_label(&need.access));
            let detail = choice.limited.as_ref().map(|fields| tr!("Fields “{}”", fields.iter().cloned().collect::<Vec<_>>().join(", ")));
            if choice.always {
                parts.push(tr!("Always allowed").to_owned());
            }
            let operation = serde_json::to_string(&Selection::Caller(revision.to_owned(), index + 1, scope.layer, scope.caller, choice.limited))?;
            result.push(Permission { operation, label: parts.join(" · "), detail, can_revoke: choice.active });
        }
        Ok(result)
    }

    fn review(&self, operation: &str, revoke: bool, window: otalk_kit::ReviewWindow) -> Result<()> {
        ensure!(self.permissions()?.iter().any(|r| r.operation == operation && (!revoke || r.can_revoke)), "Access changed. Review the current requests.");
        let review = Review::for_window(&self.profile, &self.app, operation)?;
        let response = self.owner.review_over(if revoke { review.revoke() } else { review }, window)?;
        ensure!(response["changed"] == true, olo_kit::tr!("Review canceled. Access is unchanged."));
        Ok(())
    }

    fn ask(&self, request: &ChangeRequest) -> Result<Option<String>> {
        otalk_tools::requests::ask(&self.profile.registry(), &self.app, &request.id, &request.base, request.rule.as_deref(), &request.text)
    }

    fn ask_with_summary(&self, request: &ChangeRequest) -> Result<Option<otalk_tools::requests::CheckedReply>> {
        otalk_tools::requests::ask_with_summary(&self.profile.registry(), &self.app, &request.id, &request.base, request.rule.as_deref(), &request.text)
    }

    fn choose_agent(&self, request: &ChangeRequest, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
        crate::rex::change(&self.profile, &self.app, request, cancel)
    }

    fn agent_request(&self, request: &ChangeRequest, cancel: &std::sync::atomic::AtomicBool) -> Result<Option<otalk_kit::agent::Request>> {
        if crate::rex::external() {
            self.choose_agent(request, cancel)?;
            return Ok(None);
        }
        crate::rex::embedded_change(&self.profile, &self.app, request, cancel).map(Some)
    }

    fn new_app(&self) -> Result<()> {
        crate::rex::open_new(&self.profile)
    }
}
