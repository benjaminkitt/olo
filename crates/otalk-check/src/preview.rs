//! Drive a fresh app through the callbacks exposed by the last successful view.

use std::collections::BTreeMap;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use otalk_lang::Program;
use otalk_runtime::{InputAction, InputDraft, InputFocus, Node, View};
use otalk_sandbox::Runtime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Proposal, Recorder, StopFlag, host::isolated};

/// Test data supplied by the caller. There is no lookup by profile or by window ID.
/// An in-context caller must project its data through the person's grants first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Fixture {
    /// Set the start time as a Unix timestamp in milliseconds.
    pub clock: i64,
    pub timezone: String,
    pub seed: u64,
    pub width: f64,
    pub height: f64,
    pub rows: BTreeMap<String, Vec<Value>>,
    pub settings: BTreeMap<String, Value>,
    /// Replies to pure offers, keyed by App.operation.
    pub answers: BTreeMap<String, Value>,
    /// Names are local to the simulated file panel.
    pub files: BTreeMap<String, String>,
}

impl Default for Fixture {
    fn default() -> Self {
        Self {
            // Noon in Seattle on Thursday of the example week.
            clock: 1_798_142_400_000,
            timezone: "America/Los_Angeles".into(),
            seed: 1,
            width: 800.,
            height: 600.,
            rows: BTreeMap::new(),
            settings: BTreeMap::new(),
            answers: BTreeMap::new(),
            files: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Click {
        key: String,
    },
    Fill {
        key: String,
        text: String,
    },
    Press {
        key: String,
    },
    /// Keep the key down while the simulated clock advances, then release it.
    Hold {
        key: String,
        millis: i64,
    },
    Command {
        key: String,
        action: String,
        #[serde(default)]
        args: Vec<Value>,
    },
    Event {
        name: String,
        #[serde(default)]
        args: Vec<Value>,
    },
    Advance {
        millis: i64,
    },
    Expect {
        key: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Preview {
    pub view: View,
    pub effects: Vec<Proposal>,
    pub steps: Vec<Step>,
    pub width: f64,
    pub height: f64,
}

// Keep hidden edits and cursors between steps. Strip passwords before
// replay and remove hidden and folded controls from the exported view.
fn prepare_controls(nodes: &mut Vec<Node>, export: bool) {
    if export {
        nodes.retain(|node| node.props.get("away") != Some(&Value::Bool(true)) && node.props.get("hidden") != Some(&Value::Bool(true)));
    }
    for node in nodes {
        if node.props.get("secret") == Some(&Value::Bool(true)) {
            node.props.retain(|key, _| matches!(key.as_str(), "secret" | "name" | "disabled" | "focus" | "hidden" | "away"));
            node.children.clear();
        } else {
            prepare_controls(&mut node.children, export);
        }
    }
}

fn control<'a>(view: &'a View, key: &str) -> Result<&'a Node> {
    let mut matches = view.visible_nodes().filter(|n| n.key == key);
    let Some(node) = matches.next() else { bail!("This view has no control named “{key}”.") };
    ensure!(matches.next().is_none(), "Several controls use “{key}”. Give them distinct keys.");
    Ok(node)
}

fn enabled<'a>(view: &'a View, key: &str) -> Result<&'a Node> {
    let node = control(view, key)?;
    ensure!(node.props.get("disabled") != Some(&Value::Bool(true)), "“{key}” is disabled.");
    Ok(node)
}

/// A failure in one replay step, including the view it produced.
/// Setup, input limits and cancellation between steps have no position.
#[derive(Debug)]
pub struct PreviewStepError {
    pub index: usize,
    pub cause: anyhow::Error,
}

impl std::fmt::Display for PreviewStepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Step {} failed. {}", self.index + 1, self.cause)
    }
}

impl std::error::Error for PreviewStepError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

pub fn preview(program: Arc<Program>, fixture: &Fixture, steps: &[Step]) -> Result<Preview> {
    preview_with(program, fixture, steps, &[], StopFlag::default())
}

pub(crate) fn validate(fixture: &Fixture, steps: &[Step]) -> Result<()> {
    ensure!((1.0..=16384.).contains(&fixture.width) && (1.0..=16384.).contains(&fixture.height), "Invalid preview size.");
    ensure!(steps.len() <= 1024 && serde_json::to_vec(&(fixture, steps))?.len() <= 4_194_304, "A preview can use up to 1024 steps and 4 MiB of inputs.");
    for step in steps {
        if let Step::Advance { millis } | Step::Hold { millis, .. } = step {
            ensure!(*millis >= 0, "Use a nonnegative time interval.");
        }
    }
    Ok(())
}

fn perform(app: &mut Runtime, fixture: &Fixture, view: &View, mut action: InputAction, focus: &mut InputFocus) -> Result<InputAction> {
    action.commit_counts(view, focus, |id, value| {
        app.invoke(id, &[value.into()])?;
        app.render(fixture.width, fixture.height)
    })?;
    if let Some((key, rows)) = &action.rows {
        app.set_visible(key, rows.clone(), 0..1);
    }
    if let Some(event) = action.history {
        app.event(event, &[])?;
    }
    if let Some((event, value)) = &action.event {
        app.event(event, std::slice::from_ref(value))?;
        action.after_key(|| app.render(fixture.width, fixture.height))?;
    }
    if let Some((id, args)) = &action.callback {
        app.invoke(*id, args)?;
        if let Some(next) = action.after_press(|| app.render(fixture.width, fixture.height))? {
            app.invoke(next, &[])?;
        }
    }
    Ok(action)
}

pub fn preview_with(program: Arc<Program>, fixture: &Fixture, steps: &[Step], others: &[Arc<Program>], cancel: StopFlag) -> Result<Preview> {
    replay_with(program, fixture, steps, others, cancel, Replay::Inspect).map(|replay| replay.preview(fixture))
}

/// A saved example must never send a value to a secret field. A callback
/// could otherwise include the input in a later diagnostic or effect.
pub fn preview_example_with(program: Arc<Program>, fixture: &Fixture, steps: &[Step], others: &[Arc<Program>], cancel: StopFlag) -> Result<Preview> {
    replay_with(program, fixture, steps, others, cancel, Replay::Example).map(|replay| replay.preview(fixture))
}

/// Open a fresh comparison at a saved example. The app stays in its
/// simulated store and file panel after the last step.
pub fn interactive_example(program: Arc<Program>, fixture: &Fixture, steps: &[Step], others: &[Arc<Program>], cancel: StopFlag) -> Result<Runtime> {
    interactive_example_with_effects(program, fixture, steps, others, cancel).map(|(app, _, _)| app)
}

/// Replay into the same simulated store that will handle later clicks.
/// Keep the recorder attached so its first subscriber sees the example too.
pub fn interactive_example_with_effects(program: Arc<Program>, fixture: &Fixture, steps: &[Step], others: &[Arc<Program>], cancel: StopFlag) -> Result<(Runtime, Recorder, Vec<InputDraft>)> {
    let replay = replay_with(program, fixture, steps, others, cancel, Replay::Interactive)?;
    Ok((replay.app, replay.recording, replay.drafts))
}

struct Replayed {
    app: Runtime,
    recording: Recorder,
    drafts: Vec<InputDraft>,
    view: View,
    steps: Vec<Step>,
}

impl Replayed {
    fn preview(self, fixture: &Fixture) -> Preview {
        Preview { view: self.view, effects: self.recording.take(), steps: self.steps, width: fixture.width, height: fixture.height }
    }
}

enum Replay {
    Inspect,
    Example,
    Interactive,
}

fn replay_with(program: Arc<Program>, fixture: &Fixture, steps: &[Step], others: &[Arc<Program>], cancel: StopFlag, mode: Replay) -> Result<Replayed> {
    validate(fixture, steps)?;
    ensure!(!cancel.load(Ordering::Relaxed), "The preview was cancelled.");
    let deadline = Instant::now() + Duration::from_secs(10);
    // Keep the step deadline and the VM's per-callback limits. A person
    // can leave an interactive comparison open beyond the step deadline.
    let (mut app, recording) = if matches!(mode, Replay::Interactive) {
        crate::host::build(program.clone(), fixture, others, cancel.clone(), None, None)?
    } else {
        isolated(program.clone(), fixture, others, cancel.clone(), deadline)?
    };
    app.open()?;
    let mut view = app.render(fixture.width, fixture.height)?;
    prepare_controls(&mut view.nodes, false);
    let mut focus = InputFocus::default();
    focus.replay(&mut view);
    let mut replay = |step: &Step, recorded: &mut Step| -> Result<()> {
        match step {
            Step::Click { key } => {
                if view.toggle_checked(key).is_none() {
                    enabled(&view, key)?;
                }
                perform(&mut app, fixture, &view, view.click_key(key, &mut focus)?, &mut focus)?;
            }
            Step::Fill { key, text } => {
                if enabled(&view, key)?.props.get("secret") == Some(&Value::Bool(true))
                    && let Step::Fill { text, .. } = recorded
                {
                    ensure!(matches!(mode, Replay::Inspect), "Leave secret fields out of saved examples.");
                    text.clear();
                }
                perform(&mut app, fixture, &view, view.fill_key(key, text, &mut focus)?, &mut focus)?;
            }
            Step::Press { key } | Step::Hold { key, .. } => {
                let action = view.key_action(&program, key, true, &mut focus);
                let release = perform(&mut app, fixture, &view, action, &mut focus)?.event.is_some();
                if let Step::Hold { millis, .. } = step {
                    app.advance(*millis)?;
                }
                if release {
                    perform(&mut app, fixture, &view, view.key_action(&program, key, false, &mut focus), &mut focus)?;
                }
            }
            Step::Command { key, action, args } => {
                let node = enabled(&view, key)?;
                if node.props.get("secret") == Some(&Value::Bool(true))
                    && let Step::Command { args, .. } = recorded
                {
                    ensure!(matches!(mode, Replay::Inspect), "Leave secret fields out of saved examples.");
                    args.clear();
                }
                if action == "press"
                    && args.is_empty()
                    && let Some(step) = focus.draft_step(key)
                {
                    perform(&mut app, fixture, &view, step, &mut focus)?;
                } else {
                    let callback = node.callbacks.get(action).ok_or_else(|| anyhow::anyhow!("“{key}” has no “{action}” command."))?;
                    if perform(&mut app, fixture, &view, InputAction::invoke(*callback, args.clone()), &mut focus)?.callback.is_some() {
                        focus.command_applied(node, action, args);
                    }
                }
            }
            Step::Event { name, args } => {
                if name == "blur" {
                    focus.finish_count();
                }
                app.event(name, args)?;
            }
            Step::Advance { millis } => app.advance(*millis)?,
            Step::Expect { key, text } => {
                let actual = match view.toggle_checked(key) {
                    Some(true) => "true",
                    Some(false) => "false",
                    None => {
                        let node = control(&view, key)?;
                        ensure!(text.is_empty() || node.props.get("secret") != Some(&Value::Bool(true)), "The preview can’t show the value of a secret field.");
                        node.text()
                    }
                };
                ensure!(actual == text, "“{key}” showed “{actual}”. The check expected “{text}”.");
                return Ok(());
            }
        }
        loop {
            view = app.render(fixture.width, fixture.height)?;
            let Some((key, rows)) = focus.next_slice(&view) else { break };
            app.set_visible(&key, rows, 0..1);
        }
        prepare_controls(&mut view.nodes, false);
        focus.replay(&mut view);
        Ok(())
    };
    let mut inputs = steps.to_vec();
    for (index, (step, recorded)) in steps.iter().zip(&mut inputs).enumerate() {
        ensure!(!cancel.load(Ordering::Relaxed), "The preview was cancelled.");
        ensure!(Instant::now() < deadline, "The preview timed out.");
        replay(step, recorded).map_err(|cause| PreviewStepError { index, cause })?;
    }
    ensure!(!cancel.load(Ordering::Relaxed), "The preview was cancelled.");
    ensure!(Instant::now() < deadline, "The preview timed out.");
    prepare_controls(&mut view.nodes, true);
    let drafts = if matches!(mode, Replay::Interactive) { focus.into_drafts() } else { vec![] };
    Ok(Replayed { app, recording, drafts, view, steps: inputs })
}

/// Evaluate setting ranges and effect text in the same clean environment as a check.
pub fn settings(program: Arc<Program>, fixture: &Fixture, others: &[Arc<Program>]) -> Result<Value> {
    if program.settings.is_empty() && fixture.settings.is_empty() {
        return Ok(json!({}));
    }
    let (mut app, _) = isolated(program, fixture, others, StopFlag::default(), Instant::now() + Duration::from_secs(3))?;
    Ok(app.settings()?)
}
