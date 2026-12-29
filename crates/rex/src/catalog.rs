//! Metadata reported by the server. Availability and policy can change while connected.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{ProcessOwner, list_or_empty};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct BlockAvailability {
    pub state: String,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub retry_at: Option<String>,
}

impl BlockAvailability {
    /// An absent availability object also means the block is ready.
    pub fn is_ready(&self) -> bool {
        matches!(self.state.as_str(), "available" | "ready")
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct OpenClaim {
    #[serde(deserialize_with = "list_or_empty")]
    pub types: Vec<String>,
    pub rank: String,
    pub many: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BlockFlavor {
    pub flavor: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub options_schema: Option<Value>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub ui: Vec<String>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub open: Vec<OpenClaim>,
    #[serde(default)]
    pub drag: bool,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub drop: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CreatorApi {
    pub methods: BTreeMap<String, Value>,
    pub events: BTreeMap<String, Value>,
    pub keys: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BlockCreator {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub host_id: Option<String>,
    pub plugin: Option<String>,
    pub availability: Option<BlockAvailability>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub flavors: Vec<BlockFlavor>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub features: Vec<String>,
    #[serde(default)]
    pub api: CreatorApi,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BlockCreatorList {
    #[serde(default)]
    pub generation: u64,
    #[serde(deserialize_with = "list_or_empty")]
    pub creators: Vec<BlockCreator>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BlockDescription {
    pub block: crate::ListedBlock,
    pub api: Option<CreatorApi>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PolicyRule {
    pub allowed: bool,
    pub cause: Option<String>,
    pub key: Option<String>,
    pub store: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PolicySetting {
    pub setting: String,
    pub name: String,
    pub source: Option<String>,
    pub cause: Option<String>,
    pub key: Option<String>,
    pub store: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WebsocketOrigins {
    pub any: bool,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub patterns: Vec<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DevicePolicy {
    pub managed: bool,
    pub managed_by: Option<String>,
    pub minimum_version: Option<String>,
    pub untrusted: bool,
    pub remote_access: Option<PolicyRule>,
    pub tailscale: Option<PolicyRule>,
    pub anonymous: Option<PolicyRule>,
    pub pairing: Option<PolicyRule>,
    pub network_plugins: Option<PolicyRule>,
    pub websocket_origins: Option<WebsocketOrigins>,
    #[serde(deserialize_with = "list_or_empty")]
    pub warnings: Vec<String>,
    #[serde(deserialize_with = "list_or_empty")]
    pub disabled: Vec<PolicySetting>,
    #[serde(deserialize_with = "list_or_empty")]
    pub restart_required: Vec<PolicySetting>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ServerPlugin {
    pub name: String,
    pub availability: Option<BlockAvailability>,
    pub version: Option<String>,
    pub pid: Option<u32>,
    pub last_error: Option<PluginError>,
    #[serde(default)]
    pub restarts: u64,
    #[serde(default)]
    pub update_pending: bool,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub creators: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PluginError {
    pub message: String,
    pub plugin_message: Option<String>,
    pub at: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct NetworkPlugin {
    pub network: String,
    pub state: String,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub addresses: Vec<String>,
    pub address: Option<String>,
    pub auth_url: Option<String>,
    pub error: Option<String>,
}

impl fmt::Debug for NetworkPlugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkPlugin").field("network", &self.network).field("state", &self.state).finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct PairingRequest {
    pub device_id: String,
    pub name: Option<String>,
    pub code: String,
    pub requested_at: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct PairedDevice {
    pub id: String,
    pub name: Option<String>,
    pub paired_at: Option<String>,
    #[serde(default)]
    pub connected: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct GuestDevice {
    pub id: String,
    pub client_id: String,
    pub admitted_at: String,
    #[serde(default)]
    pub connected: bool,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct PairingStatus {
    pub state: String,
    pub error: Option<String>,
    pub open_until: Option<String>,
    pub request: Option<PairingRequest>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub devices: Vec<PairedDevice>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub guests: Vec<GuestDevice>,
}

impl fmt::Debug for PairingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingStatus").field("state", &self.state).field("pending", &self.request.is_some()).finish_non_exhaustive()
    }
}

#[derive(Clone, Deserialize)]
pub struct PairingResponse {
    pub pairing: PairingStatus,
    pub link: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioSource {
    pub client_id: String,
    pub streaming: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioProblem {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioStatus {
    pub flavor: String,
    pub ready: bool,
    pub backend: String,
    pub device: Option<String>,
    pub listening: bool,
    #[serde(default)]
    pub playing: bool,
    pub source: Option<AudioSource>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub problems: Vec<AudioProblem>,
}

/// Commands and environment entries can include private data. Keep them out of diagnostics.
#[derive(Clone, Deserialize)]
pub struct ProgramResumeRecord {
    pub owner: ProcessOwner,
    pub program: String,
    pub cwd: Option<String>,
    pub reported_at: String,
    pub source: Option<String>,
    #[serde(default)]
    pub trusted: bool,
    #[serde(default)]
    pub chosen: bool,
    pub rule: Option<String>,
    pub untrusted_reason: Option<String>,
    pub program_path: Option<String>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub command: Vec<String>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub reported_command: Vec<String>,
    #[serde(default, deserialize_with = "list_or_empty")]
    pub env: Vec<String>,
}

impl fmt::Debug for ProgramResumeRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgramResumeRecord").field("pid", &self.owner.pid).field("trusted", &self.trusted).field("chosen", &self.chosen).finish_non_exhaustive()
    }
}
