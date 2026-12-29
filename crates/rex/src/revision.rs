//! The selected API belongs to one control connection. A running server's
//! maximum, its help and its creator list can describe newer operations.

use std::{
    collections::HashSet,
    sync::{Arc, RwLock},
};

use serde::Deserialize;
use serde_json::Value;

use crate::{BlockCreatorList, BlockInfo, ControlEvent, REX_API_MIN_REVISION, REX_API_REVISION, RexError, ServerIdentity, WelcomeMessage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiRange {
    pub min: u32,
    pub max: u32,
}

impl Default for ApiRange {
    fn default() -> Self {
        Self { min: REX_API_MIN_REVISION, max: REX_API_REVISION }
    }
}

impl ApiRange {
    pub const fn pinned(revision: u32) -> Self {
        Self { min: revision, max: revision }
    }

    pub(crate) fn validate(self) -> Result<(), RexError> {
        if self.min < REX_API_MIN_REVISION || self.max > REX_API_REVISION || self.min > self.max {
            return Err(RexError::Protocol(format!("invalid client API range {} to {} (supported {REX_API_MIN_REVISION} to {REX_API_REVISION})", self.min, self.max)));
        }
        Ok(())
    }
}

/// Rex deduplicates creates per principal. Two users of the same
/// server can have no account selector and still be different callers.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CreationScope {
    instance: String,
    host: String,
    identity: Arc<ServerIdentity>,
}

#[derive(Default)]
struct Inventory {
    instance_id: Option<String>,
    host_id: Option<String>,
    identity: Option<Arc<ServerIdentity>>,
    methods: Option<HashSet<String>>,
    creators: Option<Arc<BlockCreatorList>>,
    generation: u64,
    status_seq: u64,
    creator_seq: u64,
    invalidated: bool,
}

#[derive(Clone)]
pub struct Capabilities {
    pub offered: ApiRange,
    pub api_revision: u32,
    pub api_min_revision: u32,
    pub api_server_revision: u32,
    pub features: Arc<[String]>,
    inventory: Arc<RwLock<Inventory>>,
}

impl std::fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capabilities")
            .field("offered", &self.offered)
            .field("selected", &self.api_revision)
            .field("server_max", &self.api_server_revision)
            .field("creator_generation", &self.creator_generation())
            .finish_non_exhaustive()
    }
}

impl Capabilities {
    pub(crate) fn negotiate(offered: ApiRange, welcome: &mut WelcomeMessage) -> Result<Self, RexError> {
        offered.validate()?;
        let selected = welcome.api_revision;
        let server_min = welcome.api_min_revision;
        let server_max = welcome.api_server_revision;
        if !(offered.min..=offered.max).contains(&selected) || selected < server_min || (server_max != 0 && selected > server_max) {
            let advice = if server_min > offered.max {
                "Update Olo Rex Client or check its requested range."
            } else if selected < offered.min && server_max < offered.min {
                "Update the Rex server or check the requested range."
            } else {
                "Check the server's selected revision."
            };
            return Err(RexError::Protocol(format!("incompatible Rex API revision {selected} (server {server_min} to {server_max}, client {} to {}). {advice}", offered.min, offered.max)));
        }
        if welcome.limits.max_message_bytes == 0 {
            return Err(RexError::Protocol("Rex welcome has a zero message limit".into()));
        }
        if let Some(features) = &mut welcome.features {
            features.retain(|name| available_at(name, selected));
        }
        Ok(Self {
            offered,
            api_revision: selected,
            api_min_revision: server_min,
            api_server_revision: server_max,
            features: welcome.features.clone().unwrap_or_default().into(),
            inventory: Arc::default(),
        })
    }

    pub(crate) fn shares_inventory(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inventory, &other.inventory)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inventory> {
        self.inventory.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn instance_id(&self) -> Option<String> {
        self.read().instance_id.clone()
    }

    pub fn host_id(&self) -> Option<String> {
        self.read().host_id.clone()
    }

    pub fn account(&self) -> Option<String> {
        self.read().identity.as_ref()?.account.clone()
    }

    pub(crate) fn creation_scope(&self) -> Option<CreationScope> {
        let state = self.read();
        Some(CreationScope { instance: state.instance_id.clone()?, host: state.host_id.as_ref().filter(|id| !id.is_empty())?.clone(), identity: state.identity.clone()? })
    }

    pub fn creator_generation(&self) -> u64 {
        self.read().generation
    }

    pub fn creators(&self) -> Option<Arc<BlockCreatorList>> {
        self.read().creators.clone()
    }

    /// The server can advertise a newer feature even in an older welcome.
    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|n| n == name) && available_at(name, self.api_revision)
    }

    /// An operation in the selected protocol, checked against any catalog
    /// received on this connection. Unknown names need an explicit provider.
    pub fn supports(&self, method: &str) -> bool {
        if !available_at(method, self.api_revision) || matches!(method, "session.prompt" | "session.cancel_prompt") {
            return false;
        }
        let state = self.read();
        if let Some((prefix, name)) = method.rsplit_once('.') {
            if let Some(creator) = state.creators.as_ref().and_then(|l| l.creators.iter().find(|c| c.name == prefix)) {
                return creator.availability.as_ref().is_none_or(|a| a.is_ready()) && creator.api.methods.contains_key(name);
            }
            if prefix.starts_with("com.superlogical.") {
                return !state.invalidated && state.creators.is_none() && legacy_method(prefix, name);
            }
        }
        if let Some(methods) = &state.methods {
            return methods.contains(method);
        }
        rpc(method)
    }

    /// An API 75 client may ask for this optional report on a local socket.
    /// A known catalog can rule it out. The caller must check the transport.
    pub fn can_request_local_diagnostics(&self) -> bool {
        available_at("server.diagnostics", self.api_revision) && self.read().methods.as_ref().is_none_or(|methods| methods.contains("server.diagnostics"))
    }

    /// A visible pane can have a different UI from other flavors of its creator.
    /// The first UI the renderer understands wins, in the block's order.
    pub fn preferred_ui(&self, block: &BlockInfo, supported: &[&str]) -> Option<String> {
        if !block.availability.as_ref().is_none_or(|a| a.is_ready()) {
            return None;
        }
        if self.api_revision < 47 {
            return (block.creator_name == TERMINAL && supported.contains(&"terminal")).then(|| "terminal".to_owned());
        }
        if !block.ui.is_empty() {
            return block.first_supported_ui(supported).map(str::to_owned);
        }
        let creators = self.creators()?;
        let creator = creators.creators.iter().find(|c| c.name == block.creator_name)?;
        let flavor = creator.flavors.iter().find(|flavor| flavor.flavor == block.flavor)?;
        flavor.ui.iter().find(|kind| supported.contains(&kind.as_str())).cloned()
    }

    pub fn supports_block(&self, block: &BlockInfo, method: &str) -> bool {
        if block.availability.as_ref().is_some_and(|a| !a.is_ready()) {
            return false;
        }
        let (creator, name) = method.rsplit_once('.').unwrap_or((&block.creator_name, method));
        let qualified = format!("{creator}.{name}");
        // A terminal presentation shares a data stream format. A qualified
        // method still belongs exclusively to the block's creator.
        if creator != block.creator_name || !self.supports(&qualified) {
            return false;
        }
        match name {
            "drag" => block.drag,
            "drop" => !block.drop.is_empty(),
            _ => true,
        }
    }

    pub(crate) fn require(&self, name: &str, revision: u32) -> Result<(), RexError> {
        if self.api_revision < revision { Err(RexError::UnsupportedRevision { method: name.to_owned(), required: revision, selected: self.api_revision }) } else { Ok(()) }
    }

    /// Explicit raw calls may address a plugin the client has never seen.
    /// Once its creator declares the methods, only those calls can be sent.
    pub(crate) fn check_method(&self, method: &str) -> Result<(), RexError> {
        self.require(method, minimum(method))?;
        if matches!(method, "session.prompt" | "session.cancel_prompt") {
            return Err(RexError::Unavailable(method.into()));
        }
        if method.starts_with("com.superlogical.") {
            let known = {
                let state = self.read();
                state.invalidated || state.creators.is_some()
            };
            if known && !self.supports(method) {
                return Err(RexError::Unavailable(method.into()));
            }
        } else if (rpc(method) && !self.supports(method)) || (method == "server.diagnostics" && !self.can_request_local_diagnostics()) {
            return Err(RexError::Unavailable(method.into()));
        }
        Ok(())
    }

    pub(crate) fn event(&self, seq: u64, event: &ControlEvent) {
        let generation = match event {
            ControlEvent::BlockCreatorsChanged { generation } => Some(*generation),
            ControlEvent::PluginsChanged { .. } => None,
            ControlEvent::EventDropped { event_type, .. } if matches!(event_type.as_str(), "block_creators_changed" | "plugins_changed") => None,
            _ => return,
        };
        let mut state = self.inventory.write().unwrap_or_else(|e| e.into_inner());
        if seq < state.creator_seq || generation.is_some_and(|g| g <= state.generation) {
            return;
        }
        if let Some(generation) = generation {
            state.generation = generation;
        }
        state.creator_seq = seq;
        state.creators = None;
        state.invalidated = true;
        state.methods = None;
    }

    pub(crate) fn observe(&self, method: &str, seq: u64, payload: &mut Value) -> Result<(), RexError> {
        match method {
            "client.keymap" => filter_keymap(self.api_revision, payload),
            "server.status" | "session.bootstrap" => {
                let status = if method == "server.status" { &*payload } else { &payload["server_status"] };
                let Some(id) = status["instance_id"].as_str().filter(|s| !s.is_empty()) else { return Ok(()) };
                let mut state = self.inventory.write().unwrap_or_else(|e| e.into_inner());
                if state.instance_id.as_deref().is_some_and(|previous| id != previous) {
                    return Err(RexError::Protocol("Rex server instance changed on an active connection".into()));
                }
                if seq >= state.status_seq {
                    state.status_seq = seq;
                    state.instance_id = Some(id.to_owned());
                    state.host_id = status["host_id"].as_str().map(str::to_owned);
                }
            }
            "server.whoami" => {
                let identity = ServerIdentity::deserialize(&*payload).ok().map(Arc::new);
                self.inventory.write().unwrap_or_else(|e| e.into_inner()).identity = identity;
            }
            "help.all" => {
                let methods = match payload.get_mut("methods") {
                    Some(Value::Array(items)) => {
                        items.retain(|item| item["name"].as_str().is_some_and(|name| available_at(name, self.api_revision)));
                        items.iter().filter_map(|m| m["name"].as_str().map(str::to_owned)).collect()
                    }
                    Some(Value::Object(items)) => {
                        items.retain(|name, _| available_at(name, self.api_revision));
                        items.keys().cloned().collect()
                    }
                    _ => return Ok(()),
                };
                self.inventory.write().unwrap_or_else(|e| e.into_inner()).methods = Some(methods);
            }
            "block_creator.list" => {
                filter_creators(self.api_revision, payload);
                let catalog = BlockCreatorList::deserialize(&*payload).map_err(|_| RexError::Protocol("invalid Rex block creator list".into()))?;
                let mut state = self.inventory.write().unwrap_or_else(|e| e.into_inner());
                if seq < state.creator_seq || catalog.generation < state.generation {
                    return Err(RexError::Protocol("Rex block creator list changed during refresh".into()));
                }
                state.creator_seq = seq;
                state.generation = catalog.generation;
                state.creators = Some(Arc::new(catalog));
                state.invalidated = false;
            }
            _ => {}
        }
        Ok(())
    }
}

pub(crate) const TERMINAL: &str = "com.superlogical.terminal";
pub(crate) const UNIX_TUNNEL: u32 = 28;
pub(crate) const AGENT_LISTENER: u32 = 29;

fn legacy_method(creator: &str, method: &str) -> bool {
    match creator {
        TERMINAL => terminal_ui_method(method) || matches!(method, "clipboard_read" | "download_begin" | "list_dir" | "ports" | "process" | "program_status" | "upload_begin"),
        "com.superlogical.onboarding" => matches!(method, "set_step" | "state"),
        "com.superlogical.tunnel" => method == "info",
        _ => false,
    }
}

fn terminal_ui_method(name: &str) -> bool {
    matches!(name, "blob_read" | "clear" | "format" | "input_mode" | "modes" | "pwd" | "reset" | "resize" | "set_theme" | "size" | "title" | "write")
}

// Core calls through 75. Device- and creator-specific operations also
// need an advertised provider or an explicit help response.
fn rpc(name: &str) -> bool {
    matches!(
        name,
        "block.close"
            | "block.event"
            | "block.method"
            | "block_creator.list"
            | "client.action"
            | "client.inspect"
            | "client.key"
            | "client.keymap"
            | "client.list"
            | "client.perform"
            | "client.reply"
            | "client.set_label"
            | "client.set_script"
            | "client.undo_close"
            | "data.connect"
            | "focus_history.reverse"
            | "help.all"
            | "hosts.list"
            | "hosts.put"
            | "hosts.remove"
            | "server.status"
            | "server.config_reload"
            | "server.stop"
            | "server.version"
            | "server.whoami"
            | "server.focus_history.reverse"
            | "server.pairing.open"
            | "server.pairing.close"
            | "server.pairing.confirm"
            | "server.pairing.reject"
            | "server.pairing.remove"
            | "server.pairing.admit"
            | "server.plugin_restart"
            | "server.tailscale.disable"
            | "server.tailscale.enable"
            | "server.tailscale.login"
            | "server.tailscale.logout"
            | "server.tailscale.rename"
            | "session.attach"
            | "session.attach_all"
            | "session.bootstrap"
            | "session.close_layer"
            | "session.close_window"
            | "session.create"
            | "session.describe_block"
            | "session.destroy"
            | "session.detach"
            | "session.detach_block"
            | "session.disown_block"
            | "session.float_block"
            | "session.focus_block"
            | "session.focus_direction"
            | "session.focus_next_pane"
            | "session.focus_next_window"
            | "session.focus_previous_pane"
            | "session.focus_previous_window"
            | "session.focus_window"
            | "session.help"
            | "session.list"
            | "session.list_blocks"
            | "session.list_clients"
            | "session.lower_layer"
            | "session.move"
            | "session.move_block"
            | "session.move_window"
            | "session.new_block"
            | "session.new_layer"
            | "session.new_split"
            | "session.new_window"
            | "session.open_items"
            | "session.own_block"
            | "session.raise_layer"
            | "session.resize_layer"
            | "session.resize_pane"
            | "session.set_block_label"
            | "session.set_label"
            | "session.set_layer_state"
            | "session.set_window_label"
            | "session.swap_blocks"
            | "session.transfer_window"
            | "session.view"
            | "session.zoom_block"
            | "target.complete"
            | "target.resolve"
    )
}

pub(crate) fn available_at(name: &str, revision: u32) -> bool {
    minimum(name) <= revision
}

// The last two boundaries are conservative. The corresponding server
// builds exposed these operations at 69 and 75.
pub(crate) fn minimum(name: &str) -> u32 {
    match name {
        "com.superlogical.terminal.modes" => 3,
        "server.stop" => 4,
        "server.apple.privacy_status" => 5,
        "com.superlogical.terminal.blob_read" => 6,
        "com.superlogical.onboarding.set_step" | "com.superlogical.onboarding.state" => 7,
        "session.set_layer_state" => 9,
        "com.superlogical.terminal.upload_begin" => 11,
        "com.superlogical.terminal.download_begin" => 13,
        "com.superlogical.tunnel.info" | "com.superlogical.tunnel.listen" | "com.superlogical.tunnel.dial" => 14,
        "com.superlogical.terminal.ports" => 15,
        "client_prompt_requested" | "client_prompt_ended" => 17,
        "event_dropped" => 18,
        "focus_history.reverse" => 19,
        "client.undo_close" => 20,
        "session.transfer_window" => 22,
        "com.superlogical.fs.fs" | "com.superlogical.fs.download_begin" | "com.superlogical.fs.upload_begin" => 23,
        "com.superlogical.terminal.program_resume_records" => 24,
        "server.pairing.admit" => 69,
        n if n.starts_with("server.pairing.") => 30,
        "com.superlogical.terminal.input" => 35,
        "device_policy" => 39,
        n if n.starts_with("com.superlogical.audio.") => 40,
        "block_availability_changed" => 42,
        "block_creators_changed" => 43,
        "plugins_changed" | "server.plugin_restart" => 44,
        "com.superlogical.fs.drag" | "com.superlogical.terminal.drop" => 49,
        "com.superlogical.fs.drop" => 52,
        "network_plugins_changed" => 53,
        "session.open_items" => 59,
        "com.superlogical.fs.selected" => 62,
        "com.superlogical.viewer.drop" => 64,
        "server.focus_history.reverse" => 69,
        "com.superlogical.fs.menu" | "server.diagnostics" | "session.prompt" | "session.cancel_prompt" => 75,
        n if n.starts_with("com.superlogical.fs.") => 47,
        n if n.starts_with("com.superlogical.viewer.") => 60,
        _ => 1,
    }
}

// Servers can return their newest schemas on an older connection. Only
// narrow optional fields owned by the built-in creator. Keep extensions.
fn filter_schema(schema: Option<&mut Value>, revision: u32, fields: &[(&str, u32)]) {
    let Some(props) = schema.and_then(|s| s.get_mut("properties")).and_then(Value::as_object_mut) else { return };
    for &(name, since) in fields {
        if revision < since {
            props.remove(name);
        }
    }
}

fn filter_creators(revision: u32, payload: &mut Value) {
    if let Some(creators) = payload.get_mut("creators").and_then(Value::as_array_mut) {
        creators.retain_mut(|creator| {
            let Some(name) = creator.get("name").and_then(Value::as_str).map(str::to_owned) else { return false };
            if let Some(flavors) = creator.get_mut("flavors").and_then(Value::as_array_mut) {
                flavors.retain(|f| f["flavor"].as_str().is_some_and(|v| available_at(v, revision)));
                if flavors.is_empty() && name.starts_with("com.superlogical.") {
                    return false;
                }
            }
            if name == "com.superlogical.tunnel" && revision < AGENT_LISTENER {
                if let Some(flavors) = creator.get_mut("flavors").and_then(Value::as_array_mut) {
                    for flavor in flavors {
                        if matches!(flavor["flavor"].as_str(), Some("com.superlogical.tunnel.dial" | "com.superlogical.tunnel.listen")) {
                            filter_schema(flavor.get_mut("options_schema"), revision, &[("path", UNIX_TUNNEL), ("ssh_agent", AGENT_LISTENER)]);
                        }
                    }
                }
                filter_schema(creator.pointer_mut("/api/methods/info/output_schema"), revision, &[("requested_path", UNIX_TUNNEL), ("ssh_agent", AGENT_LISTENER)]);
            }
            if name == TERMINAL && (24..38).contains(&revision) {
                for path in ["/api/methods/program_resume_records/output_schema/properties/records/items", "/api/events/program_resume_changed/properties/records/items"] {
                    filter_schema(creator.pointer_mut(path), revision, &[("reported_command", 25), ("source", 27), ("env", 31), ("program_path", 38)]);
                }
            }
            if let Some(methods) = creator.pointer_mut("/api/methods").and_then(Value::as_object_mut) {
                methods.retain(|method, _| available_at(&format!("{name}.{method}"), revision));
            }
            if let Some(events) = creator.pointer_mut("/api/events").and_then(Value::as_object_mut) {
                events.retain(|event, _| match event.as_str() {
                    "program_resume_changed" => revision >= 24,
                    "ports_changed" => revision >= 16,
                    _ => true,
                });
            }
            true
        });
    }
}

pub(crate) fn filter_keymap(revision: u32, payload: &mut Value) {
    if let Some(actions) = payload.get_mut("actions").and_then(Value::as_array_mut) {
        actions.retain_mut(|action| {
            if let Some(fields) = action.as_object_mut() {
                if revision < 69 {
                    fields.remove("keys");
                } else if let Some(keys) = fields.get_mut("keys").and_then(Value::as_array_mut) {
                    for key in keys.iter_mut().filter_map(Value::as_object_mut) {
                        key.remove(if revision >= 75 { "title" } else { "args" });
                    }
                }
                if revision < 75 {
                    fields.remove("no_palette");
                }
            }
            action["name"].as_str().is_some_and(|name| available_at(name, revision))
        });
    }
    if let Some(bindings) = payload.get_mut("bindings").and_then(Value::as_array_mut) {
        bindings.retain(|binding| binding["action"].as_str().is_some_and(|name| available_at(name, revision)) && (revision >= 69 || binding["block_type"].as_str().is_none_or(str::is_empty)));
    }
}
