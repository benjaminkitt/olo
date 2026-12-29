//! A native editor can request a review without receiving a grant. Only
//! the profile owner can record a decision from the protected dialog.

use crate::{
    broker::{self, Broker},
    permission::{Review, operation_label},
    preview,
    profile::Profile,
};
use anyhow::{Context, Result, ensure};
use otalk_kit::{ChangeRequest, Permission, TrustedHost};
use std::sync::Arc;

pub struct Editor {
    pub owner: Arc<Broker>,
    pub profile: Profile,
    pub app: String,
}

impl TrustedHost for Editor {
    fn compare(&self, draft: &str) -> Result<String> {
        let started = preview::start(&self.profile, &self.app, draft)?;
        Ok(started["screen"].as_str().context("The comparison has no screen.")?.to_string())
    }

    fn review_example(&self) -> Result<otalk_check::Fixture> {
        preview::example(&self.profile, &self.app)
    }

    fn stop_preview(&self, screen: &str) -> Result<()> {
        preview::stop(&self.profile, screen)?;
        Ok(())
    }

    fn permissions(&self) -> Result<Vec<Permission>> {
        let draft = broker::load(&self.profile, &self.app, false)?;
        let source = draft.effective()?;
        let program = otalk_tools::compile(&self.profile.registry(), &draft)?;
        if program.needs.is_empty() {
            return Ok(Vec::new());
        }
        let revision = draft.expected.as_deref().context("Review the installed version of this app.")?;
        let standing = self.owner.always_allowed(&self.app, revision)?;
        let uses = source.layer_uses(&program);
        let mut result = vec![];
        for (index, need) in program.needs.iter().enumerate() {
            let owner = source.layer_at(need.at.start as usize).unwrap_or_default();
            let action = operation_label(&need.access);
            let key = need.access.to_string();
            let mut add = |layer: &str| -> Result<()> {
                let mut label = if layer.is_empty() { action.clone() } else { format!("{layer} · {action}") };
                if standing.contains(&(layer.to_owned(), key.clone())) {
                    label.push_str(" · ");
                    label.push_str(olo_kit::tr!("Always allowed"));
                }
                let operation = serde_json::to_string(&(&draft.expected, index + 1, layer))?;
                result.push(Permission { operation, label });
                Ok(())
            };
            add(owner)?;
            for &(layer, op) in &uses {
                if *op == need.access && owner != layer {
                    add(layer)?;
                }
            }
        }
        Ok(result)
    }

    fn review(&self, operation: &str, revoke: bool, window: otalk_kit::ReviewWindow) -> Result<()> {
        ensure!(self.permissions()?.iter().any(|r| r.operation == operation), "Access changed. Review the current requests.");
        let review = Review::for_window(&self.profile, &self.app, operation)?;
        let response = self.owner.review_over(if revoke { review.revoke() } else { review }, window)?;
        ensure!(response["changed"] == true, olo_kit::tr!("Review cancelled. Access is unchanged."));
        Ok(())
    }

    fn ask(&self, request: &ChangeRequest) -> Result<Option<String>> {
        otalk_tools::requests::ask(&self.profile.registry(), &self.app, &request.id, &request.base, request.rule.as_deref(), &request.text)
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
