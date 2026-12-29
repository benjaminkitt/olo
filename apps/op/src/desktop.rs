//! Read missing references through the desktop that serves this Rex pane.
//! Only the reference names cross the connection. Local fields, the user's
//! template, file paths and the command for `op run` stay on this host.

use super::{Fail, Result, text};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use olo_rex_client::{ClientIdentity, ControlClient};
use serde_json::{Value, json};
use std::{env, path::Path, time::Duration};
use tokio::{net::UnixStream, time::timeout};

fn setting(name: &str) -> Result<Option<String>> {
    env::var_os(name).filter(|raw| !raw.is_empty()).map(|s| s.into_string().map_err(|_| Fail::from(format!("op: {name} isn't valid UTF-8")))).transpose()
}

/// The desktop invokes olo-op with OLO_REX_REMOTE_HOST. Never send its
/// request back to the host, even if the desktop itself runs under Rex.
pub fn local_first(args: &super::Args) -> bool {
    // A named account is an explicit choice. A different desktop's
    // default account cannot stand in for that account.
    !args.has(&["account"])
        && env::var_os("OP_ACCOUNT").is_none_or(|v| v.is_empty())
        && env::var_os("OLO_REX_REMOTE_HOST").is_none()
        && env::var_os("OLO_SCREEN").is_none_or(|s| s.is_empty())
        && ["REX_BLOCK", "REX_SESSION"].iter().any(|name| env::var_os(name).is_some_and(|s| !s.is_empty()))
        && env::args_os().next().is_some_and(|arg| Path::new(&arg).file_name().is_some_and(|name| name == "op"))
}

pub fn fields(missing: &[&str]) -> Result<Vec<String>> {
    // One ordinary inject also works on desktops from before local lookup.
    // NUL separates fields even when their values have embedded newlines.
    let mut template = String::new();
    for (i, name) in missing.iter().enumerate() {
        if i != 0 {
            template.push('\0');
        }
        template.push_str("{{ ");
        template.push_str(name);
        template.push_str(" }}");
        if template.len() > 1024 * 1024 {
            return Err("op: the missing references exceed the Rex bridge's 1 MiB input limit".into());
        }
    }
    // Don't let a second template expansion reinterpret a host variable
    // or split a name into several references.
    if text::Template::parse(&template).references(&[])?.as_slice() != missing {
        return Err("op: a reference can't be sent to the desktop as written".into());
    }
    let bytes = request(json!({"args":["inject"],"stdin":STANDARD.encode(template)}))?;
    let output = String::from_utf8(bytes).map_err(|_| Fail::from("op: the desktop returned non-text field values"))?;
    let fields: Vec<_> = output.splitn(missing.len() + 1, '\0').map(str::to_owned).collect();
    if fields.len() != missing.len() {
        return Err("op: the desktop didn't return one value for each missing reference".into());
    }
    Ok(fields)
}

pub fn read(name: &str, omit_newline: bool) -> Result<Vec<u8>> {
    if text::reference(name, &[])? != name || !name.starts_with("op://") {
        return Err("op: the reference can't be sent to the desktop as written".into());
    }
    let mut args = vec!["read", name];
    if omit_newline {
        args.push("--no-newline");
    }
    request(json!({"args":args}))
}

fn request(args: Value) -> Result<Vec<u8>> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let link = timeout(Duration::from_secs(10), Desktop::connect()).await.map_err(|_| "op: Rex took too long to identify the desktop")??;
        // A Passwords approval may take several bridge waits. Never
        // reissue the original lookup if the connection disappears.
        let result = timeout(Duration::from_secs(300), link.fetch(args)).await;
        link.client.close();
        result.map_err(|_| Fail::from("op: timed out waiting for the desktop's answer"))?
    })
}

const LOST: &str = "op: the Olo desktop's answer was lost";
const ODD: &str = "op: incomplete answer from Olo Passwords on the desktop";

struct Desktop {
    client: ControlClient,
    id: String,
    block: Option<String>,
    session: Option<String>,
}

async fn resolve(client: &ControlClient, kind: &str, id: &str) -> Result<Option<Value>> {
    let query = json!({"queries":[id],"kinds":[kind]});
    let reply = client.call_raw_timeout("target.resolve", Some(query), Duration::from_secs(5)).await.map_err(|_| "op: Rex couldn't check the terminal's location")?;
    let row = &reply.payload["results"][0];
    let target = &row["target"];
    match row["status"].as_str() {
        Some("not_found") => Ok(None),
        Some("resolved") if target["kind"] == kind && target["session_id"].as_str().is_some_and(|s| !s.is_empty()) => Ok(Some(target.clone())),
        _ => Err("op: Rex couldn't identify the session and pane".into()),
    }
}

impl Desktop {
    async fn connect() -> Result<Self> {
        let socket = match setting("REX_SERVER")?.or(setting("REX_SERVER_SOCKET")?) {
            Some(raw) => {
                let path = Path::new(raw.strip_prefix("unix://").unwrap_or(&raw));
                if !path.is_absolute() {
                    return Err("op: this lookup needs the local Rex server socket".into());
                }
                path.to_owned()
            }
            None => {
                let runtime = env::var_os("XDG_RUNTIME_DIR").ok_or("op: no Rex server socket for this shell")?;
                let root = Path::new(&runtime);
                if !root.is_absolute() {
                    return Err("op: XDG_RUNTIME_DIR needs an absolute path".into());
                }
                [root.join("rex/server.sock"), root.join("rex/rex.sock"), root.join("rex.sock")].into_iter().find(|p| p.exists()).ok_or("op: no Rex server socket for this shell")?
            }
        };
        let stream = UnixStream::connect(socket).await.map_err(|_| "op: couldn't connect to the local Rex server")?;
        // A CLI connection lets Rex report the requesting process to
        // the desktop for its host and child permission checks.
        let identity = ClientIdentity { kind: Some("cli".into()), name: Some("Olo op".into()), ..Default::default() };
        let (client, _events) = ControlClient::connect_unix(stream, identity).await.map_err(|_| "op: couldn't open the local Rex control connection")?;
        let block = setting("REX_BLOCK")?;
        let mut session = if let Some(id) = setting("REX_SESSION")? {
            let row =
                resolve(&client, "session", &id).await?.filter(|r| r["session_id"] == id || !id.starts_with("session:") && r["label"] == id).ok_or("op: the selected Rex session is unavailable")?;
            Some(row["session_id"].as_str().unwrap().to_owned())
        } else {
            None
        };
        if let Some(pane) = &block {
            if let Some(row) = resolve(&client, "block", pane).await? {
                if row["block_id"] != *pane || session.as_ref().is_some_and(|s| row["session_id"] != *s) {
                    return Err("op: REX_BLOCK and REX_SESSION must identify the same pane and session".into());
                }
                session = Some(row["session_id"].as_str().unwrap().to_owned());
            } else if !pane.strip_prefix("block:").is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))) {
                return Err("op: REX_BLOCK needs the full Rex pane ID".into());
            }
        }
        let wanted = setting("REX_CLIENT")?;
        let list = client.client_list().await.map_err(|_| "op: Rex couldn't list the connected desktops")?;
        let mut choices = list.payload.into_iter().filter(|c| {
            c.connection_state.as_deref() == Some("connected")
                && !c.client_id.is_empty()
                && c.info.as_ref().is_some_and(|i| {
                    i.kind.as_deref() == Some("app")
                        && i.name.as_deref() == Some("Olo Rex")
                        && wanted.as_ref().is_none_or(|w| *w == c.client_id || !w.starts_with("client:") && i.label.as_ref() == Some(w))
                })
                && c.session_ids.as_ref().is_some_and(|ids| ids.iter().any(|s| !s.is_empty() && session.as_ref().is_none_or(|id| id == s)))
        });
        let id = choices.next().ok_or("op: no Olo desktop is attached to this Rex session")?.client_id;
        if choices.next().is_some() {
            return Err("op: multiple Olo desktops are connected. Set REX_CLIENT to a client ID from rex client ls --json.".into());
        }
        Ok(Self { client, id, block, session })
    }

    async fn perform(&self, action: &str, args: Value) -> Result<Value> {
        let mut payload = json!({"client_id":self.id,"action":action,"args":args,"timeout_ms":30000});
        if let Some(session) = &self.session {
            payload["session_id"] = json!(session);
        }
        if let Some(block) = &self.block {
            payload["block_id"] = json!(block);
        }
        let reply = self.client.call_raw_timeout("client.perform", Some(payload), Duration::from_secs(35)).await.map_err(|_| LOST)?;
        let mut result = reply.payload;
        let result = result.get_mut("result").ok_or(ODD)?.take();
        if result["ok"] == false {
            let reason = result["stderr"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("the desktop refused the lookup");
            return Err(format!("op: {reason}").into());
        }
        Ok(result)
    }

    async fn fetch(&self, args: Value) -> Result<Vec<u8>> {
        let mut reply = self.perform("olo.op", args).await?;
        while let Some(id) = reply["pending"].as_str().filter(|s| !s.is_empty()) {
            reply = self.perform("olo.wait", json!({"id":id})).await?;
        }
        if reply["ok"] != true {
            return Err(ODD.into());
        }
        if let Some(stdout) = reply["stdout"].as_str()
            && reply.get("files").is_none()
        {
            return Ok(stdout.as_bytes().to_vec());
        }
        // An attachment can be binary. Only accept the command's own
        // standard output. A remote reply cannot choose a path here.
        let [file] = reply["files"].as_array().ok_or(ODD)?.as_slice() else { return Err(ODD.into()) };
        if file["stdout"] != true || file.get("to").is_some() || reply["stdout"].as_str().is_some_and(|s| !s.is_empty()) {
            return Err(ODD.into());
        }
        let id = file["id"].as_str().filter(|s| !s.is_empty()).ok_or(ODD)?;
        let size = file["size"].as_u64().ok_or(ODD)?;
        let mut bytes = Vec::new();
        loop {
            let piece = self.perform("olo.file", json!({"id":id,"offset":bytes.len()})).await?;
            if piece["ok"] != true {
                return Err(ODD.into());
            }
            let more = STANDARD.decode(piece["base64"].as_str().ok_or(ODD)?).map_err(|_| ODD)?;
            let done = piece["done"].as_bool().ok_or(ODD)?;
            if piece["count"].as_u64() != Some(more.len() as u64) || (more.is_empty() && !done) {
                return Err(ODD.into());
            }
            bytes.try_reserve(more.len()).map_err(|_| "op: the file doesn't fit in memory")?;
            bytes.extend_from_slice(&more);
            if bytes.len() as u64 > size || done != (bytes.len() as u64 == size) {
                return Err(ODD.into());
            }
            if done {
                return Ok(bytes);
            }
        }
    }
}
