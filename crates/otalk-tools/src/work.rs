//! What Claude Code may do for one request, and what it has done.
//!
//! OTalk starts Claude Code with leave to run one command without asking,
//! `otalk --profile PROFILE client APP REQUEST`. That form can try drafts
//! for the app and answer the request. Nobody has to keep a window open
//! meanwhile, so each draft it checks or shows leaves a line beside the
//! request. A window reads the lines and watches their file.

use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use olo_files::file::{open_regular, read_bounded};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Operation, Request, Response};

/// Claude Code works in this folder of the profile. If a person turns on
/// its sandbox, its commands can write here and nowhere else.
pub const FOLDER: &str = ".agent";

const MOST: usize = 64;
const MAX_SIZE: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// It saved a draft or a plan and ran the checks.
    Check,
    Preview,
    /// It handed the draft over for review.
    Send,
}

impl Kind {
    /// Reading the app leaves no line.
    pub(crate) fn of(op: &Operation) -> Option<Self> {
        match op {
            Operation::Batch { .. } | Operation::Repair { .. } | Operation::ProposeMapping { .. } | Operation::UpdatePlan { submit: false, .. } => Some(Self::Check),
            Operation::Preview { .. } => Some(Self::Preview),
            Operation::Reply { .. } | Operation::UpdatePlan { submit: true, .. } => Some(Self::Send),
            _ => None,
        }
    }
}

/// One thing Claude Code did with a draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    number: u64,
    pub kind: Kind,
    began: u64,
    ended: Option<u64>,
    /// The checks passed, or the preview could be drawn.
    pub passed: bool,
}

impl Step {
    pub fn began(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.began)
    }

    /// `None` while the command runs, and after somebody killed it.
    pub fn ended(&self) -> Option<SystemTime> {
        self.ended.map(|at| UNIX_EPOCH + Duration::from_millis(at))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().try_into().unwrap_or_default()
}

fn record(question: &Path) -> PathBuf {
    question.with_extension("steps")
}

/// An unreadable record costs a few words in a window and no work.
pub(crate) fn steps(question: &Path) -> Vec<Step> {
    let read = || -> anyhow::Result<Vec<Step>> { Ok(serde_json::from_slice(&read_bounded(open_regular(&record(question))?, MAX_SIZE)?)?) };
    read().unwrap_or_default()
}

fn write(question: &Path, steps: &[Step]) -> io::Result<()> {
    let record = record(question);
    let mut file = tempfile::NamedTempFile::new_in(record.parent().unwrap_or(Path::new(".")))?;
    file.write_all(&serde_json::to_vec(steps)?)?;
    file.persist(record)?;
    Ok(())
}

/// The caller holds the lock of the questions folder for both of these.
pub(crate) fn begin(question: &Path, kind: Kind) -> io::Result<u64> {
    let mut steps = steps(question);
    let number = steps.last().map_or(0, |step| step.number.wrapping_add(1));
    steps.push(Step { number, kind, began: now(), ended: None, passed: false });
    steps.drain(..steps.len().saturating_sub(MOST));
    write(question, &steps)?;
    Ok(number)
}

pub(crate) fn end(question: &Path, number: u64, response: &Response) -> io::Result<()> {
    let mut steps = steps(question);
    let Some(step) = steps.iter_mut().find(|step| step.number == number) else { return Ok(()) };
    step.ended = Some(now());
    step.passed = response.ok && response.result["valid"] != false;
    write(question, &steps)
}

/// A note that the sandbox kept a draft from being saved. The command can
/// write it only in Claude Code’s own folder.
pub(crate) fn note(question: &Path) -> Option<PathBuf> {
    let app = question.parent()?.parent()?;
    let name = format!("{}.{}.blocked", app.file_name()?.to_str()?, question.file_stem()?.to_str()?);
    Some(app.parent()?.join(FOLDER).join(name))
}

/// The note no longer holds once a person asks again or a draft can be saved.
pub(crate) fn unblocked(question: &Path) {
    if let Some(note) = note(question) {
        let _ = fs::remove_file(note);
    }
}

/// Take away what is kept only while a request is open.
pub(crate) fn forget(question: &Path) {
    let _ = fs::remove_file(record(question));
    unblocked(question);
}

/// See whether this command can save a draft beside the request. Say what
/// to do if it can't, because Claude Code would only try again.
pub(crate) fn writable(question: &Path) -> Result<(), String> {
    let refused = match tempfile::tempfile_in(question.parent().unwrap_or(Path::new("."))) {
        Err(error) if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem) => error,
        // A full disk has its own message when the draft is saved.
        _ => {
            unblocked(question);
            return Ok(());
        }
    };
    // Only a sandbox leaves this command its own folder and no other.
    if note(question).is_some_and(|note| fs::write(note, "").is_ok()) {
        return Err("Claude Code’s sandbox keeps this command from saving a draft in OTalk. Stop here. Tell the person to type /sandbox, choose “No sandbox” and then ask again in OTalk.".into());
    }
    Err(format!("This command cannot save a draft in OTalk. {refused}. Stop here and tell the person."))
}

/// The one request that a client answers.
#[derive(Clone)]
pub(crate) struct Task {
    pub app: String,
    pub question: String,
}

impl Task {
    /// Why this command does not do what the agent asks. The person’s
    /// approval covers nothing that changes an app.
    pub fn refusal(&self, request: &Request) -> Option<String> {
        let op = &request.operation;
        if matches!(op, Operation::Create { .. } | Operation::Apply { .. } | Operation::Discard { .. } | Operation::Report { .. } | Operation::Undo | Operation::Redo) {
            return Some(format!("This command does not {}. Send a checked draft with reply. The person accepts it in OTalk.", op.name()));
        }
        if request.app != self.app {
            return Some(format!(
                "This command works on {} only. To list or read other apps, run the client without “{} {}” at the end. The person may have to allow that command first.",
                self.app, self.app, self.question
            ));
        }
        op.question().filter(|question| *question != self.question).map(|_| format!("This command answers request {} only.", self.question))
    }

    /// Claude Code shows 30,000 characters of a command’s output. Without
    /// this, one small edit to Rex gives it 110,000, and nearly all of them
    /// are the source and the steps of checks that passed. A check that
    /// didn’t pass keeps every word.
    pub fn shorten(&self, result: &mut Value) {
        let mut left_out = false;
        for side in ["/before/evidence", "/report/evidence"] {
            for check in result.pointer_mut(side).and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
                if check.get("status").is_some_and(|status| status == "passed") {
                    check.retain(|key, _| matches!(key.as_str(), "rule" | "name" | "status"));
                    left_out = true;
                }
            }
        }
        if left_out {
            if let Some(summary) = result.pointer_mut("/summary").and_then(Value::as_object_mut) {
                summary.remove("build");
            }
            result["left_out"] = json!(format!(
                "A check that passed shows only its rule, name and status here. To see its source, steps and effects, send check with the same base, the rule in rules and the draft ID in draft. Leave out draft to run it on the installed version. summary.build is left out too. It lists what the compiler reused, and only the client without “{} {}” at the end shows it.",
                self.app, self.question
            ));
        }
    }
}
