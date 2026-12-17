//! Cross-platform `op://` credential resolver using whichever `op` CLI is installed
//! (Olo Passwords' `op` on Olo Desktop, or 1Password's `op` on Linux/macOS).
//!
//! Private keys are returned strictly in memory and never written to disk.

use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum OpError {
    #[error("invalid op:// reference `{0}` (expected op://VAULT/ITEM or op://VAULT/ITEM/FIELD)")]
    InvalidRef(String),
    #[error("`op` CLI not found in PATH or standard install locations")]
    NotInstalled,
    #[error("`op` failed: {0}")]
    CommandFailed(String),
    #[error("no SSH private key found in `{0}`")]
    MissingKey(String),
}

/// Parsed `op://VAULT/ITEM[/SECTION][/FIELD]` reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpRef {
    pub raw: String,
    pub vault: String,
    pub item: String,
    pub field: Option<String>,
}

impl OpRef {
    pub fn parse(raw: &str) -> Result<Self, OpError> {
        let trimmed = raw.trim();
        let rest = trimmed.strip_prefix("op://").ok_or_else(|| OpError::InvalidRef(raw.to_owned()))?;
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 2 {
            return Err(OpError::InvalidRef(raw.to_owned()));
        }
        let vault = parts[0].to_owned();
        let item = parts[1].to_owned();
        let field = if parts.len() >= 3 { Some(parts[2..].join("/")) } else { None };
        Ok(Self { raw: trimmed.to_owned(), vault, item, field })
    }
}

/// Locate the `op` executable across PATH and standard macOS/Linux install paths.
pub fn find_op_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OLO_ARMADA_OP_BIN")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("op");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let fallbacks = [format!("{home}/.local/bin/op"), "/opt/homebrew/bin/op".to_owned(), "/usr/local/bin/op".to_owned(), "/usr/bin/op".to_owned()];
    fallbacks.into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// The `op` a program of the system's installed (root's, in a folder of root's, that only
/// root can change): the one a daemon runs, which nothing of the account's (an agent) can
/// have put in its place.
pub fn find_system_op_binary() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let roots = |p: &std::path::Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0);
    ["/usr/bin/op", "/usr/local/bin/op", "/opt/1Password/op"].into_iter().map(PathBuf::from).find(|p| {
        let Ok(real) = std::fs::canonicalize(p) else { return false };
        real.is_file() && real.ancestors().all(roots)
    })
}

/// [`read_secret`] with the system's `op` alone ([`find_system_op_binary`]).
pub fn read_secret_with_system_op(raw_ref: &str) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_system_op_binary().ok_or(OpError::NotInstalled)?;
    read_with(&op, &parsed)
}

/// Read an arbitrary secret field via `op read op://VAULT/ITEM/FIELD`.
pub fn read_secret(raw_ref: &str) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    read_with(&op, &parsed)
}

/// `op`, to be run with nothing of the daemon's ([`crate::fds::command`]).
fn op_command(op: impl AsRef<std::path::Path>) -> Command {
    crate::fds::command(op.as_ref())
}

fn read_with(op: &std::path::Path, parsed: &OpRef) -> Result<String, OpError> {
    read_output(op_command(op).args(["read", &parsed.raw]).output(), parsed)
}

fn read_output(result: std::io::Result<std::process::Output>, parsed: &OpRef) -> Result<String, OpError> {
    let out = result.map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(if err.is_empty() { format!("exit {}", out.status) } else { err }));
    }
    let secret = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_owned();
    if secret.is_empty() {
        return Err(OpError::MissingKey(parsed.raw.clone()));
    }
    Ok(secret)
}

/// Read an SSH private key in memory from an `op://` reference.
///
/// Accepts either `op://VAULT/ITEM/private key` (direct `op read`) or `op://VAULT/ITEM`
/// (tries `op read "<ref>/private key"` and falls back to `op item get` JSON).
pub fn read_ssh_private_key(raw_ref: &str) -> Result<String, OpError> {
    read_ssh_private_key_with(raw_ref, |mut cmd| cmd.output())
}

/// The desktop runs both commands under the same sign-in deadline.
pub fn read_ssh_private_key_with(raw_ref: &str, mut run: impl FnMut(Command) -> std::io::Result<std::process::Output>) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    let mut cmd = op_command(&op);
    let field = if parsed.field.is_some() { parsed.raw.clone() } else { format!("op://{}/{}/private key", parsed.vault, parsed.item) };
    cmd.args(["read", &field]);
    let read = read_output(run(cmd), &parsed);
    if parsed.field.is_some() || read.as_ref().is_ok_and(|key| key.contains("PRIVATE KEY")) {
        return read;
    }
    let mut cmd = op_command(op);
    cmd.args(["item", "get", &parsed.item, "--vault", &parsed.vault, "--format", "json"]);
    let out = run(cmd).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(err));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if let Some(fields) = val.get("fields").and_then(|f| f.as_array()) {
        for f in fields {
            let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let label = f.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let value = f.get("value").and_then(|v| v.as_str()).unwrap_or("");
            if (id.eq_ignore_ascii_case("private_key") || label.eq_ignore_ascii_case("private key") || value.contains("PRIVATE KEY")) && !value.trim().is_empty() {
                return Ok(value.trim().to_owned());
            }
        }
    }
    Err(OpError::MissingKey(parsed.raw))
}

/// Full item pulled from local Olo Passwords / 1Password CLI ready to import into a project's Vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedOpItem {
    pub tags: Vec<String>,
    pub title: String,
    pub category: String,
    pub url: Option<String>,
    pub username: Option<String>,
    pub source_op_ref: String,
    pub fields: Vec<crate::VaultFieldPayload>,
}

fn tags(item: &serde_json::Value) -> Vec<String> {
    item.get("tags").and_then(|v| v.as_array()).into_iter().flatten()
        .filter_map(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// List items available in the operator's local Olo Passwords or 1Password (`op item list --format json`).
pub fn list_items(vault: Option<&str>) -> Result<Vec<crate::OpItemOverview>, OpError> {
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    let mut cmd = op_command(op);
    cmd.args(["item", "list", "--format", "json"]);
    if let Some(v) = vault.filter(|s| !s.trim().is_empty()) {
        cmd.args(["--vault", v]);
    }
    let out = cmd.output().map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(if err.is_empty() { format!("exit {}", out.status) } else { err }));
    }
    let arr: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    let mut items = Vec::with_capacity(arr.len());
    for v in arr {
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_owned();
        let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_owned();
        if id.is_empty() && title.is_empty() {
            continue;
        }
        let vault_name = v.get("vault").and_then(|x| x.get("name")).and_then(|x| x.as_str()).unwrap_or("Default").to_owned();
        let category = v.get("category").and_then(|x| x.as_str()).unwrap_or("LOGIN").to_owned();
        let username = v.get("additional_information").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let url = v
            .get("urls")
            .and_then(|x| x.as_array())
            .and_then(|urls| urls.iter().find(|u| u.get("primary").and_then(|p| p.as_bool()) == Some(true)).or_else(|| urls.first()))
            .and_then(|u| u.get("href"))
            .and_then(|h| h.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        items.push(crate::OpItemOverview { tags: tags(&v), id, title, vault_name, category, username, url });
    }
    Ok(items)
}

/// Fetch a full credential item from local Olo Passwords / 1Password via `op item get --format json`.
/// Accepts either an `op://VAULT/ITEM[/FIELD]` reference or an item ID/title plus optional `vault`.
pub fn fetch_item(item_or_ref: &str, vault: Option<&str>) -> Result<ImportedOpItem, OpError> {
    let trimmed = item_or_ref.trim();
    let (item_arg, vault_arg, source_op_ref) = if trimmed.starts_with("op://") {
        let parsed = OpRef::parse(trimmed)?;
        let src = format!("op://{}/{}", parsed.vault, parsed.item);
        (parsed.item, Some(parsed.vault), src)
    } else {
        if trimmed.is_empty() {
            return Err(OpError::InvalidRef(item_or_ref.to_owned()));
        }
        let src = match vault.filter(|s| !s.trim().is_empty()) {
            Some(v) => format!("op://{v}/{trimmed}"),
            None => format!("op://Default/{trimmed}"),
        };
        (trimmed.to_owned(), vault.filter(|s| !s.trim().is_empty()).map(ToOwned::to_owned), src)
    };

    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    let mut cmd = op_command(op);
    cmd.args(["item", "get", &item_arg, "--format", "json"]);
    if let Some(ref v) = vault_arg {
        cmd.args(["--vault", v]);
    }
    let out = cmd.output().map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(if err.is_empty() { format!("exit {}", out.status) } else { err }));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    let title = val.get("title").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or(&item_arg).to_owned();
    let category = val.get("category").and_then(|x| x.as_str()).unwrap_or("LOGIN").to_owned();
    let url = val
        .get("urls")
        .and_then(|x| x.as_array())
        .and_then(|urls| urls.iter().find(|u| u.get("primary").and_then(|p| p.as_bool()) == Some(true)).or_else(|| urls.first()))
        .and_then(|u| u.get("href"))
        .and_then(|h| h.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut username: Option<String> = None;
    let mut fields: Vec<crate::VaultFieldPayload> = Vec::new();
    if let Some(arr) = val.get("fields").and_then(|x| x.as_array()) {
        for f in arr {
            let value = f.get("value").and_then(|x| x.as_str()).unwrap_or("");
            if value.is_empty() {
                continue;
            }
            let id = f.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let label = f.get("label").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or(id);
            let purpose = f.get("purpose").and_then(|x| x.as_str()).unwrap_or("");
            let ftype = f.get("type").and_then(|x| x.as_str()).unwrap_or("");

            let key = if purpose.eq_ignore_ascii_case("USERNAME") || id.eq_ignore_ascii_case("username") {
                username = Some(value.to_owned());
                "username".to_owned()
            } else if purpose.eq_ignore_ascii_case("PASSWORD") || id.eq_ignore_ascii_case("password") {
                "password".to_owned()
            } else if ftype.eq_ignore_ascii_case("OTP") || id.eq_ignore_ascii_case("one-time password") || id.eq_ignore_ascii_case("totp") {
                "totp".to_owned()
            } else if id.eq_ignore_ascii_case("notesPlain") {
                "notes".to_owned()
            } else {
                let raw_key = if !id.is_empty() { id } else { label };
                raw_key.to_ascii_lowercase().replace(' ', "_")
            };

            let secret = !matches!(key.as_str(), "username" | "email" | "url" | "website") || ftype.eq_ignore_ascii_case("CONCEALED") || ftype.eq_ignore_ascii_case("SSHKEY");

            fields.push(crate::VaultFieldPayload { key, label: if label.is_empty() { id.to_owned() } else { label.to_owned() }, value: value.to_owned(), secret });
        }
    }

    Ok(ImportedOpItem { tags: tags(&val), title, category, url, username, source_op_ref, fields })
}

#[cfg(test)]
#[path = "../tests/scratch/mod.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_op_references_with_and_without_field() {
        let r = OpRef::parse("op://Shared/Olo Agent Armada Key").unwrap();
        assert_eq!(r.vault, "Shared");
        assert_eq!(r.item, "Olo Agent Armada Key");
        assert_eq!(r.field, None);

        let r2 = OpRef::parse("op://Shared/Armada SSH/private key").unwrap();
        assert_eq!(r2.vault, "Shared");
        assert_eq!(r2.item, "Armada SSH");
        assert_eq!(r2.field.as_deref(), Some("private key"));

        assert!(OpRef::parse("not-op://foo/bar").is_err());
        assert!(OpRef::parse("op://only-vault").is_err());
    }

    #[test]
    fn resolves_ssh_key_and_vault_items_through_op_command() {
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        let fake_op = dir.join("op");
        std::fs::write(
            &fake_op,
            r#"#!/bin/sh
if [ "$1" = "read" ]; then
  echo '-----BEGIN OPENSSH PRIVATE KEY-----
TESTKEY
-----END OPENSSH PRIVATE KEY-----'
  exit 0
fi
if [ "$1" = "item" ] && [ "$2" = "list" ]; then
  printf '[{"id":"it-1","title":"Staging Stripe","tags":["release","work"],"vault":{"id":"v1","name":"Work"},"category":"LOGIN","additional_information":"qa@example.com","urls":[{"primary":true,"href":"https://staging.example.com"}]}]\n'
  exit 0
fi
if [ "$1" = "item" ] && [ "$2" = "get" ]; then
  printf '{"id":"it-1","title":"Staging Stripe","tags":["release","work"],"vault":{"id":"v1","name":"Work"},"category":"LOGIN","urls":[{"primary":true,"href":"https://staging.example.com"}],"fields":[{"id":"username","label":"username","purpose":"USERNAME","type":"STRING","value":"qa@example.com"},{"id":"password","label":"password","purpose":"PASSWORD","type":"CONCEALED","value":"s3cr3t-pass"}]}\n'
  exit 0
fi
exit 1
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_op, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: isolated unit test setting test-only env var.
        unsafe { std::env::set_var("OLO_ARMADA_OP_BIN", &fake_op) };
        let key = read_ssh_private_key("op://Team/AgentArmada").unwrap();
        assert!(key.contains("BEGIN OPENSSH PRIVATE KEY"));

        let list = list_items(Some("Work")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Staging Stripe");
        assert_eq!(list[0].username.as_deref(), Some("qa@example.com"));

        let item = fetch_item("op://Work/Staging Stripe", None).unwrap();
        assert_eq!(item.title, "Staging Stripe");
        assert_eq!(list[0].tags, ["release", "work"]);
        assert_eq!(item.tags, list[0].tags);
        assert_eq!(item.url.as_deref(), Some("https://staging.example.com"));
        assert_eq!(item.fields.len(), 2);
        assert_eq!(item.fields[1].key, "password");
        assert_eq!(item.fields[1].value, "s3cr3t-pass");

        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }
}
