//! Requests whose contracts depend on a negotiated revision or creator.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    AttachAllPayload, AudioStatus, BlockCreatorList, BlockDescription, ControlClient, KeyEvent, PairingResponse, Principal, ProcessOwner, ProgramResumeRecord, RexError, RpcResult,
    model::list_or_empty,
};

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ServerIdentity {
    pub principal: Principal,
    pub account: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransferWindowResponse {
    pub revision: u64,
    pub to_revision: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UndoCloseResponse {
    pub session_id: Option<String>,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OpenItem {
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenItemsResponse {
    pub block_id: String,
    pub flavor: String,
    pub mime: String,
    pub revision: u64,
}

#[derive(Default, Serialize)]
pub struct CreateBlock<'a> {
    pub flavor: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<&'a str>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalTitle {
    pub title: String,
    pub owner: Option<ProcessOwner>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalPwd {
    pub pwd: Option<String>,
    pub owner: Option<ProcessOwner>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalMode {
    pub name: String,
    pub number: u32,
    #[serde(default)]
    pub ansi: bool,
    pub set: bool,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalModes {
    pub screen: String,
    #[serde(deserialize_with = "list_or_empty")]
    pub modes: Vec<TerminalMode>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InputPart {
    Text(String),
    Paste(String),
    Key(String),
}

#[derive(Debug, Clone, Deserialize)]
pub struct InputResponse {
    pub bytes_written: u64,
}

#[derive(Clone)]
pub enum BlockEvent {
    Key(KeyEvent),
    Paste { text: String },
    Focus { focused: bool },
    Mouse(Value),
    Wheel(Value),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureOrigin {
    Active,
    History,
    Screen,
}

#[derive(Debug, Clone)]
pub enum CapturePoint {
    Cell { tag: CaptureOrigin, x: u32, y: u32 },
    Cursor,
}

impl Serialize for CapturePoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Cell { tag, x, y } => json!({ "tag": tag, "x": x, "y": y }).serialize(serializer),
            Self::Cursor => serializer.serialize_str("cursor"),
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct CaptureArea {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<CapturePoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<CapturePoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rectangle: Option<bool>,
}

/// A retry must keep the whole original payload as well as the key. The
/// server compares only the key and method for a given principal.
#[derive(Clone)]
pub struct CreateIntent {
    method: String,
    payload: Value,
    connection: crate::Capabilities,
    scope: Option<crate::revision::CreationScope>,
}

impl ControlClient {
    /// Keep this value until the request has a definitive outcome. To retry
    /// across connections, read server.status and server.whoami on the
    /// original connection before making the intent and again on its successor.
    /// If the server or identity differs, check the existing panes first.
    pub fn creation_intent(&self, method: &str, mut payload: Value) -> Result<CreateIntent, RexError> {
        let connection = self.capabilities();
        connection.require("idempotent creation", 26)?;
        if !matches!(method, "session.create" | "session.new_block" | "session.new_window" | "session.new_layer" | "session.new_split") {
            return Err(RexError::Protocol("expected a Rex creation method".into()));
        }
        let Some(fields) = payload.as_object_mut() else { return Err(RexError::Protocol("invalid creation payload".into())) };
        fields.entry("idempotency_key").or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
        let payload = connection.request(method, Some(payload))?.expect("creation needs a payload");
        Ok(CreateIntent { method: method.to_owned(), payload, scope: connection.creation_scope(), connection })
    }

    pub async fn create(&self, intent: &CreateIntent) -> Result<RpcResult<Value>, RexError> {
        let here = self.capabilities();
        if !here.shares_inventory(&intent.connection) && (intent.scope.is_none() || intent.scope != here.creation_scope()) {
            return Err(RexError::Protocol("Could not verify the original Rex server and identity. Check what opened before retrying.".into()));
        }
        self.call_raw(&intent.method, Some(intent.payload.clone())).await
    }

    pub(crate) async fn create_once(&self, method: &str, mut payload: Value) -> Result<RpcResult<Value>, RexError> {
        if self.api_revision() >= 26 && payload.get("idempotency_key").is_none() {
            payload["idempotency_key"] = json!(uuid::Uuid::new_v4().to_string());
        }
        self.call_raw(method, Some(payload)).await
    }

    pub async fn server_whoami(&self) -> Result<RpcResult<ServerIdentity>, RexError> {
        self.call("server.whoami", None).await
    }

    pub async fn block_creator_list(&self) -> Result<RpcResult<BlockCreatorList>, RexError> {
        self.call("block_creator.list", None).await
    }

    pub async fn session_describe_block(&self, session_id: &str, block_id: &str) -> Result<RpcResult<BlockDescription>, RexError> {
        self.call("session.describe_block", Some(json!({ "session_id": session_id, "block_id": block_id }))).await
    }

    pub async fn session_attach_all(&self, event_scope: &str) -> Result<RpcResult<AttachAllPayload>, RexError> {
        self.call("session.attach_all", Some(json!({ "event_scope": event_scope }))).await
    }

    pub async fn session_transfer_window(
        &self,
        session_id: &str,
        window_id: &str,
        to_session_id: &str,
        before_window_id: Option<&str>,
        focus: Option<bool>,
    ) -> Result<RpcResult<TransferWindowResponse>, RexError> {
        let mut p = json!({"session_id":session_id, "window_id":window_id, "to_session_id":to_session_id});
        if let Some(target) = before_window_id {
            p["before_window_id"] = json!(target);
        }
        if let Some(focus) = focus {
            p["focus"] = json!(focus);
        }
        self.call("session.transfer_window", Some(p)).await
    }

    pub async fn client_undo_close(&self) -> Result<RpcResult<UndoCloseResponse>, RexError> {
        self.call("client.undo_close", None).await
    }

    pub async fn block_close_with_undo(&self, session_id: &str, block_id: &str, seconds: u32) -> Result<RpcResult<Value>, RexError> {
        self.call_raw("block.close", Some(json!({"session_id":session_id, "block_id":block_id, "undoable_for_secs":seconds}))).await
    }

    pub async fn session_destroy_with_undo(&self, session_id: &str, seconds: u32) -> Result<RpcResult<Value>, RexError> {
        self.call_raw("session.destroy", Some(json!({"session_id":session_id, "undoable_for_secs":seconds}))).await
    }

    pub async fn session_close_window_with_undo(&self, session_id: &str, window_id: Option<&str>, seconds: u32) -> Result<RpcResult<Value>, RexError> {
        let mut p = json!({"session_id":session_id, "undoable_for_secs":seconds});
        if let Some(window_id) = window_id {
            p["window_id"] = json!(window_id);
        }
        self.call_raw("session.close_window", Some(p)).await
    }

    pub async fn session_focus_direction_wrapped(&self, session_id: &str, direction: &str, wrap: bool) -> Result<RpcResult<Value>, RexError> {
        self.call_raw("session.focus_direction", Some(json!({"session_id":session_id, "direction":direction, "wrap":wrap}))).await
    }

    pub async fn session_cycle_pane(&self, session_id: &str, forward: bool, wrap: bool) -> Result<RpcResult<Value>, RexError> {
        let method = if forward { "session.focus_next_pane" } else { "session.focus_previous_pane" };
        self.call_raw(method, Some(json!({"session_id":session_id, "wrap":wrap}))).await
    }

    pub async fn session_cycle_window(&self, session_id: &str, forward: bool, wrap: bool) -> Result<RpcResult<Value>, RexError> {
        let method = if forward { "session.focus_next_window" } else { "session.focus_previous_window" };
        self.call_raw(method, Some(json!({"session_id":session_id, "wrap":wrap}))).await
    }

    pub async fn session_claim_blocks(&self, session_id: &str, block_ids: &[String], take: bool) -> Result<RpcResult<Value>, RexError> {
        if block_ids.is_empty() || block_ids.iter().any(String::is_empty) {
            return Err(RexError::Protocol("select at least one block to claim".into()));
        }
        let mode = if take { "take" } else { "request" };
        self.call_raw("session.own_block", Some(json!({"session_id":session_id, "block_ids":block_ids, "mode":mode}))).await
    }

    pub async fn session_create_block(&self, session_id: &str, options: CreateBlock<'_>) -> Result<RpcResult<Value>, RexError> {
        let mut p = serde_json::to_value(options)?;
        p["session_id"] = json!(session_id);
        self.create_once("session.new_block", p).await
    }

    pub async fn session_open_items(&self, session_id: &str, opener: &str, items: &[OpenItem], index: usize) -> Result<RpcResult<OpenItemsResponse>, RexError> {
        if index >= items.len() {
            return Err(RexError::Protocol("open item index is outside the selection".into()));
        }
        let mut p = json!({"session_id":session_id, "items":items, "index":index});
        if !opener.is_empty() {
            p["opener"] = json!(opener);
        }
        self.call("session.open_items", Some(p)).await
    }

    pub async fn block_event(&self, session_id: &str, block_id: &str, event: BlockEvent) -> Result<RpcResult<Value>, RexError> {
        let (kind, payload) = match event {
            BlockEvent::Key(key) => ("key", serde_json::to_value(key)?),
            BlockEvent::Paste { text } => ("paste", json!({"text":text})),
            BlockEvent::Focus { focused } => ("focus", json!({"action":if focused { "in" } else { "out" }})),
            BlockEvent::Mouse(payload) => ("mouse", payload),
            BlockEvent::Wheel(payload) => ("wheel", payload),
        };
        self.call_raw("block.event", Some(json!({"session_id":session_id,"block_id":block_id,"event":{"type":kind,"payload":payload}}))).await
    }

    /// Rex's file browser moves one row per report, even if the delta
    /// names several lines. Keep identical reports in flight together
    /// and finish every reply before a click or a change of direction.
    pub async fn browser_wheel(&self, session_id: &str, block_id: &str, (x, y): (u16, u16), mods: &str, lines_down: i8) -> Result<(), RexError> {
        use futures_util::{StreamExt, stream::FuturesOrdered};

        let event = || BlockEvent::Wheel(json!({"x":x, "y":y, "mods":mods, "delta_x":0, "delta_y":lines_down.signum(), "delta_z":0, "delta_mode":"line"}));
        if lines_down.unsigned_abs() == 1 {
            return self.block_event(session_id, block_id, event()).await.map(|_| ());
        }
        let mut replies = FuturesOrdered::new();
        for _ in 0..lines_down.unsigned_abs() {
            replies.push_back(self.block_event(session_id, block_id, event()));
        }
        let mut result = Ok(());
        while let Some(reply) = replies.next().await {
            result = result.and(reply.map(|_| ()));
        }
        result
    }

    pub async fn terminal_input(&self, session_id: &str, block_id: &str, parts: &[InputPart]) -> Result<RpcResult<InputResponse>, RexError> {
        if parts.is_empty() {
            return Err(RexError::Protocol("terminal input needs a part".into()));
        }
        self.call_block("com.superlogical.terminal.input", session_id, block_id, Some(json!({"parts":parts}))).await
    }

    pub async fn terminal_title(&self, session_id: &str, block_id: &str) -> Result<RpcResult<TerminalTitle>, RexError> {
        self.call_block("com.superlogical.terminal.title", session_id, block_id, None).await
    }

    pub async fn terminal_pwd(&self, session_id: &str, block_id: &str) -> Result<RpcResult<TerminalPwd>, RexError> {
        self.call_block("com.superlogical.terminal.pwd", session_id, block_id, None).await
    }

    pub async fn terminal_modes(&self, session_id: &str, block_id: &str) -> Result<RpcResult<TerminalModes>, RexError> {
        self.call_block("com.superlogical.terminal.modes", session_id, block_id, None).await
    }

    pub async fn terminal_program_resume_records(&self, session_id: &str, block_id: &str) -> Result<RpcResult<Vec<ProgramResumeRecord>>, RexError> {
        #[derive(Deserialize)]
        struct Records {
            #[serde(deserialize_with = "list_or_empty")]
            records: Vec<ProgramResumeRecord>,
        }
        let result: RpcResult<Records> = self.call_block("com.superlogical.terminal.program_resume_records", session_id, block_id, None).await?;
        Ok(RpcResult { seq: result.seq, payload: result.payload.records })
    }

    pub async fn audio_status(&self, session_id: &str, block_id: &str) -> Result<RpcResult<AudioStatus>, RexError> {
        self.call_block("com.superlogical.audio.status", session_id, block_id, None).await
    }

    /// Return the exact stream format offered by this connection for an installed flavor.
    pub fn audio_protocol(&self, flavor: &str) -> Option<&'static str> {
        if self.is_closed() {
            return None;
        }
        self.capabilities().audio_protocol(flavor)
    }

    pub async fn pairing_open(&self, name: Option<&str>) -> Result<RpcResult<PairingResponse>, RexError> {
        self.call("server.pairing.open", name.map(|name| json!({"name":name}))).await
    }

    pub async fn pairing_close(&self) -> Result<RpcResult<PairingResponse>, RexError> {
        self.call("server.pairing.close", None).await
    }

    pub async fn pairing_confirm(&self, device_id: &str) -> Result<RpcResult<PairingResponse>, RexError> {
        self.call("server.pairing.confirm", Some(json!({"device_id":device_id}))).await
    }

    pub async fn pairing_reject(&self, device_id: &str) -> Result<RpcResult<PairingResponse>, RexError> {
        self.call("server.pairing.reject", Some(json!({"device_id":device_id}))).await
    }

    pub async fn pairing_admit(&self, device_id: &str, session_id: Option<&str>, block_id: Option<&str>) -> Result<RpcResult<String>, RexError> {
        #[derive(Deserialize)]
        struct Admission {
            address: String,
        }
        let mut p = json!({ "device_id": device_id });
        if let Some(session_id) = session_id {
            p["session_id"] = json!(session_id);
        }
        if let Some(block_id) = block_id {
            p["block_id"] = json!(block_id);
        }
        let r: RpcResult<Admission> = self.call("server.pairing.admit", Some(p)).await?;
        Ok(RpcResult { seq: r.seq, payload: r.payload.address })
    }

    pub async fn pairing_remove(&self, device_id: &str) -> Result<RpcResult<PairingResponse>, RexError> {
        self.call("server.pairing.remove", Some(json!({"device_id":device_id}))).await
    }
}
