//! The trusted host keeps the versions a provider returned. The broker
//! cannot supply provider handles, request credentials or replacement data.

use anyhow::Result;
use jiff::Timestamp;
use olo_calendar::dav::Server;
use otalk_providers::{
    Error, Request,
    calendar::{Calendar, Meeting},
    mail::Delivery,
    tasks::{Edit, Task, Tasks},
};
use otalk_store::{Inverse, Store};
use serde::Serialize;

/// Include only effects of the reviewed action. Each writable provider
/// receives a new request with its own approval and cancellation handle.
pub enum OutsideChange<'a> {
    Task { provider: &'a Tasks, request: &'a Request, before: &'a Task, after: &'a Task, changed: &'a Edit },
    Occurrence { provider: &'a mut Calendar, server: &'a Server, request: &'a Request, before: &'a Meeting, after: &'a Meeting },
    Mail(Delivery),
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutsideResult {
    Confirmed { provider: &'static str },
    Unconfirmed { provider: &'static str, reason: String },
    Sent,
    DeliveryUnknown,
}

impl OutsideChange<'_> {
    fn request(self) -> OutsideResult {
        let (provider, result) = match self {
            Self::Mail(Delivery::Sent) => return OutsideResult::Sent,
            Self::Mail(Delivery::Uncertain) => return OutsideResult::DeliveryUnknown,
            Self::Task { provider, request, before, after, changed } => {
                let result = if before.link() != after.link() {
                    Err(Error::Replaced)
                } else if changed.title.as_ref().is_some_and(|title| *title != after.data().title) || changed.notes.as_ref().is_some_and(|notes| *notes != after.data().notes) {
                    Err(Error::Conflict)
                } else {
                    let was = before.data();
                    let edit = Edit { title: changed.title.as_ref().map(|_| was.title.clone()), notes: changed.notes.as_ref().map(|_| was.notes.clone()) };
                    provider.edit(request, after, edit, Timestamp::now()).map(|_| ())
                };
                ("To-Do", result)
            }
            Self::Occurrence { provider, server, request, before, after } => {
                let result =
                    if before.id() != after.id() { Err(Error::Replaced) } else { provider.move_occurrence(request, server, after, before.start.clone(), before.end.clone(), Timestamp::now()) };
                ("Calendar", result)
            }
        };
        match result {
            Ok(()) => OutsideResult::Confirmed { provider },
            Err(Error::Uncertain) => OutsideResult::Unconfirmed { provider, reason: "Check the original before trying again.".into() },
            Err(reason) => OutsideResult::Unconfirmed { provider, reason: reason.to_string() },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct UndoReport {
    pub undid: i64,
    pub redo: i64,
    pub local_changes: usize,
    pub outside: Vec<OutsideResult>,
    pub message: String,
}

/// Run on a worker. A stale local plan stops the action before another
/// provider sees a request. After the local commit each result stands on
/// its own. The redo revision covers only the local records.
pub fn undo<'a>(store: &Store, plan: &Inverse, now: i64, approved: impl IntoIterator<Item = OutsideChange<'a>>) -> Result<UndoReport> {
    let redo = store.apply_inverse(plan, now)?;
    let local_changes = plan.changes.iter().filter(|row| row.current != row.proposed).count();
    let mut message = match local_changes {
        1 => "Reversed one local change.".to_string(),
        n => format!("Reversed {n} local changes."),
    };
    let outside = approved.into_iter().map(OutsideChange::request).collect::<Vec<_>>();
    for result in &outside {
        match result {
            OutsideResult::Confirmed { provider } => message.push_str(&format!(" {provider} confirmed the requested change.")),
            OutsideResult::Unconfirmed { provider, reason } => message.push_str(&format!(" {provider} did not confirm the change. {reason}")),
            OutsideResult::Sent => message.push_str(" The sent message cannot be recalled."),
            OutsideResult::DeliveryUnknown => message.push_str(" Mail delivery is unconfirmed. Check Sent before sending again."),
        }
    }
    Ok(UndoReport { undid: plan.sequence, redo, local_changes, outside, message })
}
