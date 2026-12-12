//! Preview and confirmation of an existing agent's new launch settings.

use serde::{Deserialize, Serialize};

use crate::{CliKind, Effort};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessEffort {
    #[default]
    Keep,
    Default,
    Set(Effort),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessChoice {
    pub cli: CliKind,
    pub model: Option<String>,
    #[serde(default)]
    pub effort: HarnessEffort,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSettings {
    pub cli: CliKind,
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessPreview {
    pub agent_id: String,
    pub source: HarnessSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_reported_model: Option<String>,
    pub target: HarnessSettings,
    pub running: bool,
    pub restart_now: bool,
    pub auto_approve_off: bool,
    pub token_pool_off: bool,
    pub account_connectors_off: bool,
    pub account_connectors_always: bool,
    #[serde(default)]
    pub removed: RemovedLaunch,
}

/// The preview and audit record name the removed settings without their values.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedLaunch {
    /// Some with no names means the entry had only unnamed arguments.
    pub flags: Option<Vec<String>>,
    pub env: Vec<String>,
    pub provider_account: bool,
    pub allow_rules: usize,
}

impl HarnessPreview {
    pub fn changes_harness(&self) -> bool {
        self.source.cli != self.target.cli
    }
}

/// Pi’s thinking levels stop at xhigh. The other coding harnesses use
/// the same choices as the launch dialog.
pub fn available_efforts(cli: CliKind, model: Option<&str>) -> impl Iterator<Item = Effort> + use<> {
    Effort::choices(cli, model.map(str::trim)).iter().copied().filter(move |level| {
        cli != CliKind::Command && !(cli == CliKind::Pi && *level == Effort::Max)
    })
}

pub fn supports_effort(cli: CliKind, model: Option<&str>, effort: Effort) -> bool {
    available_efforts(cli, model).any(|candidate| candidate == effort)
}
