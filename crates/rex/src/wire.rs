//! Validate the meaning of a request before sending it. In particular, an
//! older server may accept a creation request while ignoring its destination.

use serde_json::{Value, json};

use crate::{
    ApiRange, Capabilities, RexError,
    revision::{AGENT_LISTENER, UNIX_TUNNEL, filter_keymap, minimum},
};

/// Only common, read-only queries and the initial subscription can travel
/// with hello. A registration or mutation always needs a welcome.
pub(crate) fn early(method: &str, payload: Option<&Value>, range: ApiRange) -> bool {
    match method {
        "server.status" | "server.version" | "hosts.list" => payload.is_none(),
        "session.bootstrap" => payload.and_then(Value::as_object).is_some_and(|fields| {
            fields.keys().all(|key| match key.as_str() {
                "event_scope" | "preferred_session_id" | "attach_session_ids" => true,
                "data_tickets" => range.min >= 8 && fields[key].as_array().is_some_and(|a| a.iter().all(|r| !is_audio(r))),
                _ => false,
            })
        }),
        _ => false,
    }
}

pub(crate) fn encode(id: &str, method: &str, payload: Option<Value>, limit: usize) -> Result<String, RexError> {
    let mut request = json!({"type":"request", "id":id, "method":method});
    if let Some(payload) = payload {
        request["payload"] = payload;
    }
    let body = serde_json::to_string(&request)?;
    if body.len() > limit {
        return Err(RexError::MessageTooLarge { size: body.len(), limit });
    }
    Ok(body)
}

fn is_audio(request: &Value) -> bool {
    request["creator_name"] == "com.superlogical.audio" || request["subprotocol"].as_str().is_some_and(|p| p.starts_with("rex.data.audio."))
}

impl Capabilities {
    pub(crate) fn audio_protocol(&self, flavor: &str) -> Option<&'static str> {
        if !self.supports("com.superlogical.audio.status") || !self.supports("data.connect") {
            return None;
        }
        let creators = self.creators()?;
        let creator = creators.creators.iter().find(|c| c.name == "com.superlogical.audio")?;
        if !creator.flavors.iter().any(|f| f.flavor == flavor) {
            return None;
        }
        match flavor {
            "com.superlogical.audio.microphone" => Some(crate::data::MICROPHONE),
            "com.superlogical.audio.speaker" if self.api_revision == 40 => Some(crate::data::SPEAKER_40),
            "com.superlogical.audio.speaker" => Some(crate::data::SPEAKER),
            _ => None,
        }
    }

    fn check_stream(&self, request: &Value) -> Result<(), RexError> {
        if !is_audio(request) {
            return Ok(());
        }
        self.require("audio", 40)?;
        let protocol = request["subprotocol"].as_str().unwrap_or_default();
        let flavor = match protocol {
            crate::data::MICROPHONE => "com.superlogical.audio.microphone",
            crate::data::SPEAKER_40 | crate::data::SPEAKER => "com.superlogical.audio.speaker",
            _ => return Err(RexError::Protocol("unsupported Rex audio format for this connection".into())),
        };
        if protocol == crate::data::SPEAKER {
            self.require("stereo speaker", 41)?;
        }
        if request["data_ref_id"] != "audio" || request.get("creator_name").is_some_and(|name| name != "com.superlogical.audio") {
            return Err(RexError::Protocol("invalid Rex audio channel".into()));
        }
        if self.audio_protocol(flavor) != Some(protocol) {
            return Err(RexError::Unavailable(flavor.into()));
        }
        Ok(())
    }

    fn creation(&self, value: &Value) -> Result<(), RexError> {
        let mut nodes = vec![value];
        while let Some(node) = nodes.pop() {
            if let Some(children) = node.as_array() {
                nodes.extend(children);
                continue;
            }
            if node.get("host").is_some() {
                self.require("host selection", 45)?;
            }
            if let Some(flavor) = node["flavor"].as_str() {
                self.require(flavor, minimum(flavor))?;
                if flavor.starts_with("com.superlogical.audio.") && self.audio_protocol(flavor).is_none() {
                    return Err(RexError::Unavailable(flavor.into()));
                }
                if flavor.starts_with("com.superlogical.tunnel.") {
                    let options = &node["options"];
                    if options.get("path").is_some() {
                        self.require("Unix tunnel", UNIX_TUNNEL)?;
                    }
                    if options.get("ssh_agent").is_some() {
                        self.require("SSH agent listener", AGENT_LISTENER)?;
                    }
                }
                if let Some(catalog) = self.creators()
                    && let Some(creator) = catalog.creators.iter().find(|c| c.flavors.iter().any(|f| f.flavor == flavor))
                    && creator.availability.as_ref().is_some_and(|a| !a.is_ready())
                {
                    return Err(RexError::Unavailable(flavor.into()));
                }
            }
            // Only creation leaves select a host. A program's options may
            // independently contain a field named "host".
            for key in ["initial_windows", "layout", "split", "before", "after", "block", "layers"] {
                if let Some(child) = node.get(key) {
                    nodes.push(child);
                }
            }
        }
        Ok(())
    }

    fn retention(&self, payload: &mut Value) -> Result<(), RexError> {
        let Some(fields) = payload.as_object_mut() else { return Ok(()) };
        let seconds = match (fields.remove("undoable"), fields.remove("undoable_for_secs")) {
            (None, None) => return Ok(()),
            (Some(Value::Bool(false)), None) => return Ok(()),
            (Some(Value::Bool(true)), None) => 60,
            (None, Some(duration)) => duration.as_u64().ok_or_else(|| RexError::Protocol("invalid close retention".into()))?.min(600),
            _ => return Err(RexError::Protocol("ambiguous close retention".into())),
        };
        if seconds > 0 {
            self.require("undoable close", 20)?;
            if self.api_revision >= 33 {
                fields.insert("undoable_for_secs".into(), json!(seconds));
            } else {
                fields.insert("undoable".into(), Value::Bool(true));
            }
        }
        Ok(())
    }

    fn block_args(&self, method: &str, args: &mut Value) -> Result<(), RexError> {
        match method {
            "com.superlogical.terminal.format" | "format" => {
                if args.get("area").is_some() {
                    self.require("terminal capture area", 37)?;
                }
                if self.api_revision < 6
                    && let Some(fields) = args.as_object_mut()
                {
                    fields.remove("max_bytes");
                }
            }
            "com.superlogical.viewer.open" | "open" if args.get("items").is_some() => {
                self.require("multi-item viewer", 63)?;
            }
            "com.superlogical.fs.drop" | "com.superlogical.terminal.drop" | "drop" => {
                if args["items"].as_array().is_some_and(|items| items.iter().any(|item| item.get("ref").is_some())) {
                    self.require("cross-host drop", 51)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn request(&self, method: &str, mut payload: Option<Value>) -> Result<Option<Value>, RexError> {
        self.check_method(method)?;
        let Some(p) = payload.as_mut() else { return Ok(None) };
        match method {
            "session.bootstrap" => {
                if self.api_revision < 8 {
                    if let Some(fields) = p.as_object_mut() {
                        fields.remove("data_tickets");
                    }
                } else if let Some(tickets) = p["data_tickets"].as_array() {
                    for ticket in tickets {
                        self.check_stream(ticket)?;
                    }
                }
            }
            "data.connect" => self.check_stream(p)?,
            "server.tailscale.enable" => {
                if p.get("control_url").is_some() {
                    self.require("Tailscale control URL", 10)?;
                }
                if p.get("outbound").is_some() {
                    self.require("Tailscale outbound routing", 32)?;
                }
            }
            "session.new_block" | "session.create" | "session.new_window" | "session.new_layer" | "session.new_split" => {
                if let Some(key) = p.get("idempotency_key") {
                    self.require("idempotent creation", 26)?;
                    if !key.as_str().is_some_and(|s| (1..=128).contains(&s.len())) {
                        return Err(RexError::Protocol("a creation key needs 1 to 128 bytes".into()));
                    }
                }
                self.creation(p)?;
            }
            "block.close" | "session.close_window" | "session.destroy" => self.retention(p)?,
            "client.keymap" => {
                filter_keymap(self.api_revision, p);
                for key in ["defaults", "overrides"] {
                    if let Some(layers) = p.get_mut(key).and_then(Value::as_array_mut) {
                        for layer in layers {
                            filter_keymap(self.api_revision, layer);
                        }
                    }
                }
            }
            "client.action" | "client.perform" | "block.method" => {
                let key = if method == "block.method" { "method" } else { "action" };
                if let Some(name) = p[key].as_str().map(str::to_owned) {
                    let required = match name.as_str() {
                        "input" => 35,
                        "program_resume_records" => 24,
                        "selected" => 62,
                        "drag" | "drop" => 49,
                        "menu" => 75,
                        _ => minimum(&name),
                    };
                    if method == "block.method" {
                        self.require(&name, required)?;
                    }
                    self.check_method(&name)?;
                    if let Some(args) = p.get_mut("args") {
                        self.block_args(&name, args)?;
                    }
                }
            }
            _ if method.starts_with("com.superlogical.") => {
                if let Some(args) = p.get_mut("args") {
                    self.block_args(method, args)?;
                }
            }
            _ => {}
        }
        Ok(payload)
    }
}
