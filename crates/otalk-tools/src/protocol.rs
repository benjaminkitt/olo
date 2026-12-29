//! Wire version 1. The request ID belongs to the caller. A draft ID refers
//! to immutable edits on one revision, including edits that failed to compile.

use std::collections::BTreeMap;

use otalk_check::{Expectation, Fixture, Step};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewKind {
    Visual,
    Observation,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Request {
    pub version: u32,
    pub id: String,
    #[serde(default)]
    pub app: String,
    pub window: Option<String>,
    pub base: Option<String>,
    #[serde(flatten)]
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "op", deny_unknown_fields)]
pub enum Operation {
    Discover,
    /// Find editable blocks, insertion points and checks in the installed
    /// sources. The optional query narrows the results to a task.
    Outline {
        #[serde(default)]
        query: String,
    },
    Requests,
    /// Inspect a pending App Update question. Read one file or block at a time.
    UpdateInfo {
        request: String,
        path: Option<String>,
    },
    /// Try a complete merge with example data. Only submit queues an answer.
    UpdatePlan {
        request: String,
        #[serde(default)]
        choices: BTreeMap<String, UpdateChoice>,
        #[serde(default)]
        edits: Vec<Edit>,
        summary: Option<String>,
        #[serde(default)]
        submit: bool,
    },
    /// Save a checked draft as a local reply for review. The active app stays open.
    Reply {
        request: String,
        draft: String,
    },
    Guide {
        topic: String,
    },
    Create {
        name: String,
        publisher: String,
    },
    Read {
        path: String,
        draft: Option<String>,
    },
    /// Return the composed module for a byte offset in the active app
    /// or a draft based on that revision.
    ReadEffective {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<String>,
    },
    Locate {
        control: String,
    },
    Rule {
        rule: String,
    },
    Definition {
        definition: String,
    },
    Complete {
        prefix: String,
    },
    /// Inspect a file-local UTF-8 byte offset in the active revision.
    InspectSource {
        path: String,
        byte: usize,
        #[serde(default)]
        prefix: String,
    },
    /// Describe a layer edit without creating a draft or running checks.
    PlanLayer {
        edit: Edit,
    },
    Batch {
        edits: Vec<Edit>,
        /// A new behavior must fail at each named assertion on the base.
        #[serde(default)]
        expect: Vec<Expectation>,
    },
    /// A single declarative mapping. The request cannot grant access or
    /// alter the app's existing source.
    ProposeMapping {
        lens: String,
    },
    Repair {
        draft: String,
        edits: Vec<Edit>,
        expect: Option<Vec<Expectation>>,
    },
    Preview {
        draft: Option<String>,
        #[serde(default)]
        fixture: Fixture,
        /// Replay these steps on both versions.
        #[serde(default)]
        steps: Vec<Step>,
        /// Continue on the draft to try controls the active app lacks.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        draft_steps: Vec<Step>,
    },
    Check {
        #[serde(default)]
        rules: Vec<String>,
    },
    Report {
        rule: String,
        kind: ReviewKind,
        note: String,
    },
    Apply {
        draft: String,
    },
    Discard {
        draft: String,
    },
    Undo,
    Redo,
    Cancel {
        request: String,
    },
    Progress {
        request: String,
    },
}

impl Operation {
    pub(crate) fn writes(&self) -> bool {
        matches!(
            self,
            Self::Create { .. }
                | Self::Reply { .. }
                | Self::UpdatePlan { submit: true, .. }
                | Self::Batch { .. }
                | Self::ProposeMapping { .. }
                | Self::Repair { .. }
                | Self::Apply { .. }
                | Self::Discard { .. }
                | Self::Report { .. }
                | Self::Undo
                | Self::Redo
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSide {
    Mine,
    Update,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum UpdateChoice {
    Side(UpdateSide),
    Merge { merge: String },
}

/// A batch or repair can include several edits. For a `check` edit, send
/// only the OTalk statements inside the braces as one string in `steps`.
/// Reusing a rule ID and check name replaces that check’s steps.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "edit", deny_unknown_fields)]
pub enum Edit {
    Write { path: String, text: String },
    Replace { path: String, old: String, new: String },
    Asset { path: String, bytes: Vec<u8> },
    Check { rule: String, name: String, steps: String },
    Setting { name: String, value: Value },
    Dependency { app: String, version: u32 },
    Access { declaration: String },
    Toggle { layer: String, enabled: bool },
    Duplicate { layer: String, id: String, name: String },
    Rename { layer: String, name: String },
    Remove { layer: String },
    Reorder { layers: Vec<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Problem {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Response {
    pub version: u32,
    pub id: String,
    pub revision: Option<String>,
    pub ok: bool,
    pub result: Value,
    pub error: Option<Problem>,
}

impl Response {
    pub(crate) fn empty(id: String) -> Self {
        Self { version: VERSION, id, revision: None, ok: false, result: Value::Null, error: None }
    }
    pub(crate) fn fail(mut self, code: &str, message: impl Into<String>) -> Self {
        self.error = Some(Problem { code: code.into(), message: message.into() });
        self
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Event {
    pub request: String,
    pub phase: String,
    pub rule: Option<String>,
    pub done: usize,
    pub total: usize,
}

pub fn schema() -> Value {
    json!({
        "version":VERSION,
        "request":schema_for!(Request),
        "response":schema_for!(Response),
        "event":schema_for!(Event)
    })
}
