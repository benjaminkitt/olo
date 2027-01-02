//! Wire version 1. The request ID belongs to the caller. A draft ID refers
//! to immutable edits on one revision, including edits that failed to compile.

use std::{borrow::Cow, collections::BTreeMap};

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

/// A short demonstration on an empty preview fixture. Both versions run
/// the shared steps, then the draft can try controls it adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplyExample {
    pub width: Option<u16>,
    pub height: Option<u16>,
    /// Replay these steps on both versions.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Continue on the draft. Both lists together take 1 to 32 steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draft_steps: Vec<Step>,
}

impl ReplyExample {
    /// Start both sides of a saved example with identical dimensions,
    /// an empty store and the same simulated clock.
    pub fn fixture(&self) -> anyhow::Result<Fixture> {
        crate::requests::check_example(self)?;
        let mut fixture = Fixture::default();
        if let Some(width) = self.width {
            fixture.width = width.into();
        }
        if let Some(height) = self.height {
            fixture.height = height.into();
        }
        Ok(fixture)
    }

    /// Replay each side in one pass so the draft keeps the shared state.
    pub fn sequence(&self, side: PreviewSide) -> Cow<'_, [Step]> {
        side.sequence(&self.steps, &self.draft_steps)
    }

    /// The first interactive frame continues from this side's last input.
    pub fn clock_after(&self, start: i64, side: PreviewSide) -> i64 {
        self.steps.iter().chain(side.suffix(&self.draft_steps)).fold(start, |time, step| match step {
            Step::Advance { millis } | Step::Hold { millis, .. } => time.saturating_add(*millis),
            _ => time,
        })
    }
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
        /// Compare opens each version at the end of its example steps.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        example: Option<ReplyExample>,
        #[serde(default)]
        submit: bool,
    },
    /// Save a checked draft as a local reply for review. The active app stays open.
    Reply {
        request: String,
        draft: String,
        /// A short explanation for the person, displayed with the draft.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Show how the app changes after an interaction. Include a
        /// summary explaining how to try the example.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        example: Option<ReplyExample>,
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
    /// Run the checks of these rules, or all of them, and return each step.
    Check {
        #[serde(default)]
        rules: Vec<String>,
        /// Use this draft in place of the active app.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<String>,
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

    /// The change request that this reads or answers.
    pub(crate) fn question(&self) -> Option<&str> {
        match self {
            Self::Reply { request, .. } | Self::UpdateInfo { request, .. } | Self::UpdatePlan { request, .. } => Some(request),
            _ => None,
        }
    }

    /// The name that a request gives in `op`.
    pub(crate) fn name(&self) -> String {
        serde_json::to_value(self).ok().and_then(|op| op["op"].as_str().map(str::to_owned)).unwrap_or_default()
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreviewSide {
    Before,
    After,
}

impl PreviewSide {
    fn suffix(self, draft_steps: &[Step]) -> &[Step] {
        match self {
            Self::Before => &[],
            Self::After => draft_steps,
        }
    }

    pub(crate) fn sequence<'a>(self, steps: &'a [Step], draft_steps: &'a [Step]) -> Cow<'a, [Step]> {
        let suffix = self.suffix(draft_steps);
        if suffix.is_empty() {
            Cow::Borrowed(steps)
        } else if steps.is_empty() {
            Cow::Borrowed(suffix)
        } else {
            Cow::Owned([steps, suffix].concat())
        }
    }

    /// The replay counts from zero across both lists. The caller needs
    /// the index in the list that supplied the failing step.
    pub(crate) fn step_error(self, shared: usize, error: anyhow::Error) -> anyhow::Error {
        let Some(step) = error.downcast_ref::<otalk_check::PreviewStepError>() else { return error };
        let (list, index) = match (self, step.index.checked_sub(shared)) {
            (Self::After, Some(index)) => (PreviewList::DraftSteps, index),
            _ => (PreviewList::Steps, step.index),
        };
        error.context(PreviewPosition { side: self, list, index })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreviewList {
    Steps,
    DraftSteps,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct PreviewPosition {
    pub side: PreviewSide,
    pub list: PreviewList,
    /// Zero-based position in the named list of the request.
    pub index: usize,
}

impl std::fmt::Display for PreviewPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = match self.side {
            PreviewSide::Before => "Before the change",
            PreviewSide::After => "After the change",
        };
        let list = match self.list {
            PreviewList::Steps => "shared",
            PreviewList::DraftSteps => "draft",
        };
        write!(f, "{side}, {list} step {} failed.", self.index + 1)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Problem {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewPosition>,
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
        self.error = Some(Problem { code: code.into(), message: message.into(), preview: None });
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
