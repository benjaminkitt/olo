//! Antigravity and Pi take no server list for one start. Each gets a file in the run's own
//! folder, which is new for every start and removed with the run: Antigravity a plugin in a
//! folder that `--add-dir` adds to its workspace, Pi an extension that registers each server
//! for that session. Neither file holds a secret, and Armada writes nothing in the account's
//! own configuration.
use super::{Path, Result, agy_settings_unwritten, error};
use crate::endpoints::SERVERS_DIR;
use serde_json::{Map, Value};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};

/// The plugin's folder under `.agents/plugins`, and its name.
const PLUGIN: &str = "olo-armada-mcp";
/// The extension's file in the run's own folder.
const EXTENSION: &str = "olo-armada-mcp.mjs";

/// A new folder of ours, or an error where anything has the name already.
fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// A new file of ours that holds `text`, or an error where anything has the name already.
fn private_file(path: &Path, text: &str) -> io::Result<()> {
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?.write_all(text.as_bytes())
}

/// Writes the plugin with this start's servers and adds its folder to Antigravity's
/// workspace. Returns that folder, which the run has to trust for the plugin to load, or None
/// where no server applies. What a failure leaves goes with the run's folder.
pub(super) fn antigravity(run: &Path, flags: &[String], servers: Map<String, Value>, argv: &mut Vec<String>) -> Result<Option<String>> {
    if servers.is_empty() {
        return Ok(None);
    }
    // (The run's settings are where Armada trusts the folder.)
    if crate::harness::agy_flags_give_settings(flags) {
        return Err(error("This Antigravity agent’s --settings flag keeps it from its MCP servers. Remove the flag, or clear Antigravity for those servers in MCPs & Skills."));
    }
    let mut dir = run.join(SERVERS_DIR);
    // (The settings are JSON, which can't name a path that isn't UTF-8.)
    let workspace = dir.to_str().ok_or_else(agy_settings_unwritten)?.to_owned();
    let mut write = || {
        private_dir(&dir)?;
        for name in [".agents", "plugins", PLUGIN] {
            dir.push(name);
            private_dir(&dir)?;
        }
        private_file(&dir.join("plugin.json"), &serde_json::json!({ "name": PLUGIN }).to_string())?;
        private_file(&dir.join("mcp_config.json"), &serde_json::json!({ "mcpServers": servers }).to_string())
    };
    write().map_err(|_: io::Error| agy_settings_unwritten())?;
    let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    argv.splice(at..at, ["--add-dir".to_owned(), workspace.clone()]);
    Ok(Some(workspace))
}

/// Writes the extension with this start's servers and passes it to Pi.
pub(super) fn pi(run: &Path, servers: Map<String, Value>, argv: &mut Vec<String>) -> Result<()> {
    if servers.is_empty() {
        return Ok(());
    }
    let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    if let Some(flag) = crate::harness::pi_flag_against_mcp(argv) {
        return Err(error(&format!("This Pi agent’s {flag} flag keeps it from its MCP servers. Remove the flag, or clear Pi for those servers in MCPs & Skills.")));
    }
    // (JSON is JavaScript. Pi has registered servers from extensions since 0.99; an older
    // Pi says why it has none.)
    let text = format!(
        "// Olo Agent Armada's MCP servers for this run of Pi alone.\nconst servers = {};\nexport default function (pi) {{\n  if (typeof pi.registerMcpServer !== \"function\") throw new Error(\"Olo Agent Armada's MCP servers need Pi 0.99 or later.\");\n  for (const [name, config] of Object.entries(servers)) pi.registerMcpServer(name, config);\n}}\n",
        Value::Object(servers)
    );
    let unwritten = || error("Armada couldn’t write this run’s Pi extension, so Pi can’t get its MCP servers.");
    let file = run.join(EXTENSION);
    let arg = file.to_str().ok_or_else(unwritten)?.to_owned();
    private_file(&file, &text).map_err(|_| unwritten())?;
    argv.splice(at..at, ["--extension".to_owned(), arg]);
    Ok(())
}
