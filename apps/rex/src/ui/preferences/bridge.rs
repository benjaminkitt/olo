//! Preferences for the built-in OTalk Rex client after [`crate::HostedRex::prepare`].
//!
//! The host owns this API. Keep it off the general script and remote command
//! interfaces. Settings can include private paths and a shell command.
//! Use [`Edit::BeginEdit`] once when opening the editor. A refresh uses
//! [`snapshot`] so it leaves that editor's Revert values alone.

use crate::settings::otalk::{self, Effect, Kind, Setting, SettingsModel};
use serde::Serialize;
use serde_json::json;

pub use super::book::{Book, Editor, Item, Section, install};
pub use super::report::{ReportBook, ReportPage};
pub use crate::settings::otalk::ThemeEdit;

/// Apply an edit after the workspace has confirmed the request locally.
/// The regular settings queue serializes writes from all visible windows.
pub fn submit_theme(edit: ThemeEdit, done: impl FnOnce(Result<serde_json::Value, String>) + Send + 'static) -> Result<(), String> {
    super::enqueue(Box::new(move |model| edit.apply(model)), Box::new(done))
}

pub use crate::settings::otalk::Channels;

#[cfg(test)]
mod outcomes;
#[cfg(test)]
mod tests;

/// A control's current value. Serialized rows include `kind` and `value`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Value {
    Switch(bool),
    Choice(String),
    Number(f64),
    Text(String),
    Status(Channels),
}

/// Inclusive numerical limits and the distance between keyboard steps.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Range {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

/// One preference. The host translates the English title and group when
/// drawing. Keep the exact ID and group for edit requests.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    pub id: &'static str,
    pub title: &'static str,
    pub group: &'static str,
    #[serde(flatten)]
    pub value: Value,
    /// Choice values or the supported sound names for a status.
    pub choices: &'static [&'static str],
    pub range: Option<Range>,
    pub available: bool,
    pub changed: bool,
    pub at_default: bool,
}

/// A single full ID, a group returned by [`snapshot`], or all editable rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Setting(String),
    Group(String),
    All,
}

/// Requests accepted from the built-in preferences controls. Setting a
/// value never runs another client command or imports a file.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    BeginEdit,
    Set { id: String, value: Value },
    Defaults(Scope),
    Revert(Scope),
}

fn active() -> Result<std::sync::Arc<SettingsModel>, String> {
    crate::alternate::profile().and_then(|_| otalk::initialized()).ok_or_else(|| "Open the OTalk Rex client first.".into())
}

/// Return the values already in memory. This never opens the native
/// profile, starts the hub or resets Revert.
pub fn snapshot() -> Result<Vec<Row>, String> {
    rows(active()?.as_ref())
}

/// Open the Preferences screen defined by the current OTalk workspace.
/// An optional full ID selects and reveals that setting.
pub fn open(focus: Option<&str>) -> Result<(), String> {
    active()?;
    super::panel::open(focus)
}

/// Queue a change immediately. The returned future resolves after the
/// private save and live update, with the rows for this edit even if
/// another edit has since finished. Dropping the future leaves the edit
/// queued. The host can also use this before starting the terminal hub.
pub fn submit(edit: Edit) -> impl std::future::Future<Output = Result<Vec<Row>, String>> + Send + 'static {
    let (send, receive) = tokio::sync::oneshot::channel();
    let queued = active().and_then(|_| prepare(edit)).and_then(|work| {
        super::enqueue(
            work,
            Box::new(move |result| {
                let _ = send.send(result.and_then(|_| active()));
            }),
        )
    });
    async move {
        queued?;
        let model = receive.await.map_err(|_| "The preferences writer stopped.")??;
        rows(&model)
    }
}

fn rows(model: &SettingsModel) -> Result<Vec<Row>, String> {
    otalk::SETTINGS
        .iter()
        .map(|s| {
            let id = s.id;
            let value = match s.kind {
                Kind::Switch(_) => Value::Switch(model.flag(id)),
                Kind::Choice(..) => Value::Choice(model.text(id).into()),
                Kind::Number(..) => Value::Number(model.value(id).as_f64().ok_or("Invalid numeric preference.")?),
                Kind::Text(_) => Value::Text(model.text(id).into()),
                Kind::Status(_) => Value::Status(serde_json::from_value(model.value(id).clone()).map_err(|e| e.to_string())?),
            };
            let range = if let Kind::Number(_, min, max, step) = s.kind { Some(Range { min, max, step }) } else { None };
            let choices = if matches!(s.kind, Kind::Status(_)) { otalk::SOUNDS } else { model.choices_for(s) };
            Ok(Row { id, value, choices, range, title: s.title, group: s.group, available: otalk::supported(id), changed: model.changed_in_host(id), at_default: model.at_default(s) })
        })
        .collect()
}

fn editable(id: &str) -> Result<&'static Setting, String> {
    otalk::SETTINGS.iter().find(|s| s.id == id && otalk::supported(id)).ok_or_else(|| "Unknown or unavailable setting.".into())
}

fn prepare(edit: Edit) -> Result<super::Edit, String> {
    let revert = matches!(&edit, Edit::Revert(_));
    match edit {
        Edit::BeginEdit => Ok(Box::new(|model| {
            model.begin_host_edit();
            Ok((Effect::None, serde_json::Value::Null))
        })),
        Edit::Set { id, value } => {
            let args = match (editable(&id)?.kind, value) {
                (Kind::Switch(_), Value::Switch(b)) => json!({"value":b}),
                (Kind::Choice(..), Value::Choice(s)) | (Kind::Text(_), Value::Text(s)) => json!({"value":s}),
                (Kind::Number(..), Value::Number(n)) if n.is_finite() => json!({"value":n}),
                (Kind::Status(_), Value::Status(rule)) => json!(rule),
                _ => return Err("This value does not match the setting.".into()),
            };
            super::request(&id, args)
        }
        Edit::Defaults(scope) | Edit::Revert(scope) => {
            let scope = match scope {
                Scope::Setting(id) => editable(&id)?.id,
                Scope::Group(name) => otalk::SETTINGS.iter().find(|s| s.group == name).ok_or("Unknown settings group.")?.group,
                Scope::All => "all",
            };
            Ok(Box::new(move |model| {
                let changes = if revert { model.revert_host(scope)? } else { model.defaults(scope)? };
                Ok((if changes.is_empty() { Effect::None } else { Effect::All }, serde_json::Value::Null))
            }))
        }
    }
}
