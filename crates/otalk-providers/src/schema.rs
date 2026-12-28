//! Describe a source before opening an account or reading any records.

use otalk_lang::types::Type;
use serde::Serialize;

use crate::{API_VERSION, Grant, Kind, Projection};

#[derive(Serialize)]
pub struct Schema {
    pub version: u16,
    pub kind: &'static str,
    pub fields: Vec<Field>,
}

#[derive(Serialize)]
pub struct Field {
    pub name: &'static str,
    pub ty: Type,
    pub about: &'static str,
    /// Native operations can edit this value. Moving one occurrence
    /// requires both endpoints and an editable calendar.
    pub writable: bool,
}

pub(crate) fn field_type(field: &str) -> Type {
    match field {
        "start" | "end" | "date" => Type::Time,
        "order" | "bytes" => Type::Int,
        "read" | "offline" | "partial" => Type::Bool,
        "attachments" => Type::list(Type::Text),
        _ => Type::Text,
    }
}

fn description(name: &str) -> &'static str {
    match name {
        "title" => "Title in the original app.",
        "list" => "To-Do list ID.",
        "section" => "Board column in To-Do.",
        "order" => "Position within the list. Lower numbers come first.",
        "status" => "Task status (open, doing, done or cancelled).",
        "notes" => "Task notes.",
        "due" => "Due date or date and time in the original time zone.",
        "reminder" => "Absolute time or signed seconds before the due time.",
        "attachments" => "Attachment names.",
        "start" => "First instant in the interval.",
        "end" => "First instant after the interval.",
        "timeKind" => "How Calendar interprets the start (date, floating or zoned).",
        "startsAt" => "Original start as a date, floating time or zoned time.",
        "endsAt" => "Original end as a date, floating time or zoned time.",
        "name" => "File name in the selected folder.",
        "bytes" => "File length in bytes.",
        "subject" => "Subject in the cached message header.",
        "date" => "Message timestamp.",
        "sender" => "Sender’s email address.",
        "mailbox" => "Mailbox name on the server.",
        "conversation" => "Mail conversation key.",
        "read" => "Mail has marked this message as read.",
        "offline" => "Mail is showing cached messages offline.",
        "partial" => "The cache holds only part of this mailbox.",
        _ => unreachable!("unknown provider field"),
    }
}

impl Kind {
    fn schema(self, scope: Option<&Grant>) -> Schema {
        let fields = self
            .fields()
            .iter()
            .copied()
            .filter(|name| scope.is_none_or(|g| g.allows(name)))
            .map(|name| {
                let editable = match self {
                    Kind::Task => matches!(name, "title" | "notes"),
                    Kind::Meeting => matches!(name, "start" | "end") && scope.is_none_or(|g| g.allows("start") && g.allows("end")),
                    _ => false,
                };
                Field { name, ty: field_type(name), about: description(name), writable: editable && scope.is_none_or(|g| g.0.writable) }
            })
            .collect();
        Schema { version: API_VERSION, kind: self.name(), fields }
    }
}

/// The static source catalog for trusted tools. A caller proposing a
/// mapping over granted records should use [Projection::schemas].
pub fn schemas() -> Vec<Schema> {
    [Kind::Task, Kind::Document, Kind::Meeting, Kind::Busy, Kind::Message].into_iter().map(|kind| kind.schema(None)).collect()
}

impl Projection {
    pub fn schemas(&self) -> Vec<Schema> {
        self.sources.values().filter_map(|g| g.access(|_| g.0.kind.schema(Some(g))).ok()).collect()
    }
}
