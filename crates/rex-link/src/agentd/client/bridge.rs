//! The caller's own connection supplies Rex with its peer PID. Keep the
//! request and every wait for its result on that connection and client.

use std::path::Path;
use std::time::Duration;

use olo_rex_link::agents::wire::{Request, Response};
use serde_json::{Value, json};

use crate::agentd::rex::{Rex, RexErr};

const NO_DESKTOP: &str = "no Olo desktop is connected to this Rex session";
const UNCERTAIN: &str = "the desktop's answer was lost. Delivery is unknown. Check before sending again";

pub(super) fn perform(server: &Path, request: &Request, action: &str, args: Value) -> Response {
    let wanted = match std::env::var("REX_CLIENT") {
        Ok(id) if !id.is_empty() => Some(id),
        Err(std::env::VarError::NotUnicode(_)) => return Response::err(&request.op, "REX_CLIENT isn't valid UTF-8", 69),
        _ => None,
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return Response::err(&request.op, "couldn't start a Rex connection", 69);
    };
    rt.block_on(async {
        let Ok((rex, _events)) = Rex::connect(server).await else {
            return Response::err(&request.op, "this Rex server couldn't be reached", 69);
        };
        call(&rex, request, action, args, wanted.as_deref()).await
    })
}

pub(crate) async fn call(rex: &Rex, request: &Request, action: &str, args: Value, wanted: Option<&str>) -> Response {
    let fail = |why, code| Response::err(&request.op, why, code);
    let block = &request.block;
    if block.is_empty() {
        return fail("run this command in a Rex pane", 69);
    }
    let session = if request.session.is_empty() {
        let Ok(result) = rex.call("target.resolve", json!({"kinds":["block"],"queries":[block]})).await else {
            return fail("this pane's Rex session couldn't be found", 69);
        };
        let row = &result["results"][0];
        let target = &row["target"];
        if row["status"] != "resolved" || target["kind"] != "block" || target["block_id"].as_str() != Some(block.as_str()) {
            return fail("this pane's Rex session couldn't be found", 69);
        }
        target["session_id"].as_str().unwrap_or_default().to_owned()
    } else {
        request.session.clone()
    };
    if session.is_empty() {
        return fail("this pane's Rex session couldn't be found", 69);
    }
    let Ok(list) = rex.call("client.list", json!({"session_id": session})).await else { return fail(NO_DESKTOP, 69) };
    let mut apps = list["clients"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| {
            c["connection_state"] == "connected"
                && c["info"]["kind"] == "app"
                && c["info"]["name"] == "Olo Rex"
                && wanted.is_none_or(|id| c["client_id"] == id || !id.starts_with("client:") && c["info"]["label"] == id)
                && c["session_ids"].as_array().is_some_and(|ids| ids.iter().any(|s| s == session.as_str()))
        })
        .filter_map(|c| c["client_id"].as_str().filter(|id| !id.is_empty()));
    let Some(app) = apps.next() else {
        return fail(if wanted.is_some() { "the selected Olo desktop isn't attached here. Check REX_CLIENT." } else { NO_DESKTOP }, 69);
    };
    if apps.next().is_some() {
        return fail("more than one Olo desktop is connected. Set REX_CLIENT to the client ID from rex client ls --json.", 69);
    }
    let lost = || if action == "olo.targets" { fail("the desktop didn't return the list of agents", 69) } else { fail(UNCERTAIN, 75) };
    let perform = |action: &str, args: Value| {
        let payload = json!({"client_id":app,"session_id":session,"block_id":block,"action":action,"args":args,"timeout_ms":30000});
        rex.call_within("client.perform", payload, Duration::from_secs(35))
    };
    let mut reply = perform(action, args).await;
    // A slow delivery returns a wait ID. Losing an answer must never
    // cause another delivery attempt, even when the desktop reconnects.
    let until = tokio::time::Instant::now() + Duration::from_secs(150);
    let mut waiting = false;
    loop {
        let result = match reply {
            Ok(answer) => answer,
            Err(RexErr::Api { code, .. }) if !waiting && code == "refused" => return fail("the Olo desktop refused this request", 69),
            Err(RexErr::Api { code, .. }) if !waiting && matches!(code.as_str(), "unknown_action" | "action_not_found" | "unsupported" | "not_supported") => {
                return fail("update Olo Rex Client on the connected desktop to use agent references and targets", 69);
            }
            Err(_) => return lost(),
        };
        let r = &result["result"];
        if let Some(id) = r["pending"].as_str().filter(|s| !s.is_empty()) {
            waiting = true;
            let Ok(next) = tokio::time::timeout_at(until, perform("olo.wait", json!({"id":id}))).await else { return lost() };
            reply = next;
            continue;
        }
        let Some(ok) = r["ok"].as_bool() else { return lost() };
        if (waiting && !ok && r["data"]["code"].is_null()) || (ok && action == "olo.tell" && r["data"].get("delivered").is_none()) {
            return lost();
        }
        let code = if ok { 0 } else { r["data"]["code"].as_i64().filter(|c| (1..=255).contains(c)).unwrap_or(1) as i32 };
        return Response { ok, code, data: r["data"].clone(), stdout: r["stdout"].as_str().unwrap_or_default().to_owned(), stderr: r["stderr"].as_str().unwrap_or_default().to_owned() };
    }
}
