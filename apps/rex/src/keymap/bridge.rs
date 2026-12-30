use serde_json::{Value, json};

/// Metadata for a single client-registerable Rex action.
#[derive(Debug, Clone)]
pub struct ActionSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub keywords: &'static [&'static str],
    pub args_schema: Option<Value>,
}

/// What a program on a host may ask of this computer through the
/// server (`client.perform`: a link opened, a notice, the clipboard set,
/// an Agent Screen), carried out by the hub where the host's permissions
/// allow (`handle_client_perform`; Preferences ▸ Rex). Declared to the
/// server with Rex's commands, since it refuses to pass on what a
/// client hasn't said it offers; not commands of the person's, and in
/// no palette.
pub fn bridge_catalog() -> Vec<ActionSpec> {
    catalog_with_panels(crate::program_ui::available())
}

pub(super) fn catalog_with_panels(panels: bool) -> Vec<ActionSpec> {
    // (`args`: the command's own arguments, in order; omitted when empty because
    // Rex's Lua 5.1 encodes an empty table as `{}` rather than `[]`.)
    let command = || Some(json!({"type":"object","properties":{"args":{"type":"array","items":{"type":"string"}}}}));
    let start_schema = {
        let mut props = serde_json::Map::new();
        props.insert("cli".into(), json!({ "type": "string", "enum": ["claude", "codex", "agy", "command"] }));
        for k in [
            "model",
            "effort",
            "name",
            "desktop",
            "resume",
            "session_id",
            "title",
            "role",
            "cwd",
            "parent",
            "prompt",
            "permission_mode",
            "approval",
            "mode",
            "add_dir",
            "agent",
            "profile",
            "settings",
            "system_prompt",
            "append_system_prompt",
            "project",
            "input_format",
            "output_format",
        ] {
            props.insert(k.into(), json!({ "type": "string" }));
        }
        for k in [
            "trust",
            "continue",
            "last",
            "fork",
            "full_auto",
            "approve_for_me",
            "dangerously_skip_permissions",
            "allow_dangerously_skip_permissions",
            "strict_mcp_config",
            "new_project",
            "remote_agent",
            "remote_control",
            "search",
            "no_alt_screen",
            "no_daemon",
            "print",
            "stream",
            "focus",
            "close_on_exit",
            "json",
        ] {
            props.insert(k.into(), json!({ "type": "boolean" }));
        }
        // (`command`: a command of the asker's own in a child tab, its program and arguments.)
        for k in ["unset_env", "allowed_tools", "disallowed_tools", "add_dirs", "configs", "mcp_configs", "image", "extra", "args", "command"] {
            props.insert(k.into(), json!({ "type": "array", "items": { "type": "string" } }));
        }
        props.insert("env".into(), json!({ "type": "object" }));
        props.insert("sandbox".into(), json!({}));
        props.insert("worktree".into(), json!({}));
        json!({ "type": "object", "properties": props })
    };
    let mut commands = vec![
        ActionSpec {
            id: "olo.tell",
            title: "Send a Message to a Rex Agent",
            category: "Olo Bridge",
            keywords: &["agent", "message"],
            args_schema: Some(json!({
                "type":"object", "properties":{"target":{"type":"string"},"text":{"type":"string"},"wait":{"type":"integer"},"json":{"type":"boolean"}},
                "required":["target","text","wait","json"]
            })),
        },
        ActionSpec {
            id: "olo.targets",
            title: "List Connected Rex Hosts, Sessions and Agents",
            category: "Olo Bridge",
            keywords: &["agent", "reference", "session"],
            args_schema: Some(json!({"type":"object","properties":{"json":{"type":"boolean"}}})),
        },
        ActionSpec {
            id: "olo.agent.start",
            title: "Launch a Native Nested Subagent Tab in Olo Rex Client",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "tab", "claude", "codex", "agy", "spawn"],
            args_schema: Some(start_schema),
        },
        ActionSpec {
            id: "olo.agent.list",
            title: "List Nested Subagent Tabs in This Rex Session",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "list", "tree"],
            args_schema: Some(
                json!({"type":"object","properties":{"args":{"type":"array","items":{"type":"string"}},"all":{"type":"boolean"},"fast":{"type":"boolean"},"parent":{"type":"string"},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.status",
            title: "Inspect a Nested Subagent Tab’s Live Status",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "status", "state"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.read",
            title: "Read a Nested Subagent Tab’s Screen or Scrollback",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "read", "tail", "output"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"lines":{"type":"integer"},"scrollback":{"type":"boolean"},"ansi":{"type":"boolean"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.watch",
            title: "Wait for an Event or Pattern on One or All Nested Subagent Tabs",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "watch", "wait", "alert", "question", "approval"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"targets":{"type":"array","items":{"type":"string"}},"all":{"type":"boolean"},"since":{"type":"integer"},"parent":{"type":"string"},"on":{},"match":{"type":"string"},"regex":{"type":"string"},"timeout":{"type":"integer"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.send",
            title: "Send Text, Control Keys, or Special Keys to a Nested Subagent Tab",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "send", "input", "keys", "ctrl"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"text":{"type":"string"},"enter":{"type":"boolean"},"paste":{"type":"boolean"},"verify":{"type":"boolean"},"force":{"type":"boolean"},"ctrl":{"type":"string"},"key":{"type":"string"},"keys":{"type":"array","items":{"type":"string"}},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.approve",
            title: "Approve Once or Reject an Active Tool Approval Dialog on a Nested Subagent Tab",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "approve", "deny", "permission", "once"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"once":{"type":"boolean"},"session":{"type":"boolean"},"no":{"type":"boolean"},"reason":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.stop",
            title: "Stop and Close a Launched Nested Subagent Tab",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "stop", "close", "kill", "save"],
            args_schema: Some(
                json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"force":{"type":"boolean"},"tree":{"type":"boolean"},"keep_tab":{"type":"boolean"},"save":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.prune",
            title: "Prune This Tab’s Exited Subagent Records",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "prune", "clean", "exited"],
            // (`session`: every tab's of the session; `all`: every session's. Neither by default: 2026-11-27.)
            args_schema: Some(
                json!({"type":"object","properties":{"session":{"type":"boolean"},"all":{"type":"boolean"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"json":{"type":"boolean"}}}),
            ),
        },
        ActionSpec {
            id: "olo.agent.focus",
            title: "Focus a Nested Subagent Tab in Olo Rex Client",
            category: "Olo Bridge",
            keywords: &["agent", "subagent", "focus", "switch"],
            args_schema: Some(json!({"type":"object","properties":{"target":{"type":"string"},"id":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"}}})),
        },
        ActionSpec {
            id: "olo.open",
            title: "Open a Link or a File on the Olo Desktop",
            category: "Olo Bridge",
            keywords: &["browser", "chrome", "xdg-open"],
            args_schema: Some(json!({"type":"object","properties":{"target":{"type":"string"}},"required":["target"]})),
        },
        ActionSpec { id: "olo.op", title: "Ask Olo Passwords (1Password’s Command Line)", category: "Olo Bridge", keywords: &["op", "secret", "password"], args_schema: command() },
        ActionSpec {
            id: "olo.screen",
            title: "Use an Olo Agent Screen (olo-screen’s Command Line)",
            category: "Olo Bridge",
            keywords: &["agent screen", "headless", "olo-screen"],
            args_schema: command(),
        },
        ActionSpec {
            id: "olo.send", title: "Save Files of the Host’s on the Olo Desktop", category: "Olo Bridge", keywords: &["send", "download", "files", "folder", "copy"], args_schema: command()
        },
        ActionSpec {
            id: "olo.get",
            title: "Fetch a Local Desktop File (`rex://local/…`) onto the Host",
            category: "Olo Bridge",
            keywords: &["get", "fetch", "local", "desktop", "file", "rex://local"],
            args_schema: command(),
        },
        ActionSpec {
            id: "olo.ls",
            title: "List a Local Desktop Folder (`rex://local/…`)",
            category: "Olo Bridge",
            keywords: &["ls", "list", "local", "desktop", "folder", "rex://local"],
            args_schema: command(),
        },
        ActionSpec {
            id: "olo.sync",
            title: "Keep a Folder of the Host’s in Step on the Olo Desktop",
            category: "Olo Bridge",
            keywords: &["sync", "keep", "folder", "download", "watch"],
            args_schema: command(),
        },
        ActionSpec {
            id: "olo.forward",
            title: "Reach a Server of the Host’s from the Olo Desktop",
            category: "Olo Bridge",
            keywords: &["forward", "port", "localhost", "tunnel"],
            args_schema: command(),
        },
        ActionSpec {
            id: "olo.run",
            title: "Run a Command on the Olo Desktop",
            category: "Olo Bridge",
            keywords: &["run", "exec", "command", "desktop"],
            args_schema: Some(json!({"type":"object","properties":{"id":{"type":"string"},"args":{"type":"array","items":{"type":"string"}}}})),
        },
        ActionSpec {
            id: "olo.run.poll",
            title: "Stream Output of a Running Desktop Command",
            category: "Olo Bridge",
            keywords: &["run", "poll", "stream"],
            args_schema: Some(json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]})),
        },
        ActionSpec {
            id: "olo.run.cancel",
            title: "Cancel a Running Desktop Command",
            category: "Olo Bridge",
            keywords: &["run", "cancel", "kill"],
            args_schema: Some(json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]})),
        },
        ActionSpec {
            id: "olo.file",
            title: "Fetch a Picture an Answer Named",
            category: "Olo Bridge",
            keywords: &["picture", "file"],
            args_schema: Some(json!({"type":"object","properties":{"id":{"type":"string"},"offset":{"type":"integer"}},"required":["id"]})),
        },
        ActionSpec {
            id: "olo.wait",
            title: "Wait for a Command Still Running on the Olo Desktop",
            category: "Olo Bridge",
            keywords: &["pending"],
            args_schema: Some(json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]})),
        },
        ActionSpec {
            id: "olo.notify",
            title: "Send Olo Desktop Notification",
            category: "Olo Bridge",
            keywords: &["notification", "alert"],
            args_schema: Some(json!({"type":"object","properties":{"title":{"type":"string"},"body":{"type":"string"}},"required":["title"]})),
        },
        ActionSpec {
            id: "olo.clipboard.set",
            title: "Set Olo Clipboard",
            category: "Olo Bridge",
            keywords: &["copy", "clipboard"],
            args_schema: Some(json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]})),
        },
        ActionSpec { id: "olo.clipboard.get", title: "Read Olo Clipboard", category: "Olo Bridge", keywords: &["paste", "clipboard"], args_schema: Some(json!({"type":"object","properties":{}})) },
    ];
    if panels {
        commands.push(ActionSpec {
            id: "olo.ui",
            title: "Show a Program Panel",
            category: "Olo Bridge",
            keywords: &["panel", "otalk"],
            args_schema: Some(json!({"type":"object","properties":{"request":{"type":"string"}},"required":["request"]})),
        });
    }
    commands
}
