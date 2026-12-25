//! Change a model or harness for a person or the project's named lead.

use std::io::{IsTerminal as _, Write as _};

use olo_armada_proto::harness_change::{HandoverChoice, HarnessChoice, HarnessEffort, HarnessPreview, HarnessSettings, available_efforts, supports_effort};
use olo_armada_proto::{CliKind, Effort, Request, ResponseData, RpcEnvelope, RpcReply};

const USAGE: &str = "oa agent harness TREE HANDLE --cli claude|codex|agy|pi [--model MODEL] [--effort LEVEL|default] [--handover recorded|reported|fresh] [--restart-now] [--yes]";

pub(crate) fn run(args: &[String], json: bool) -> i32 {
    match run_command(args, json) {
        Ok(code) => code,
        Err((code, why)) => {
            if json {
                println!("{}", serde_json::json!({"ok": false, "error": why}));
            } else {
                eprintln!("error: {why}");
            }
            code
        }
    }
}

fn run_command(args: &[String], json: bool) -> Result<i32, (i32, String)> {
    let [tree, handle, tail @ ..] = args else { return Err((2, USAGE.into())) };
    let mut options = crate::cli::options_of(tail, &["--cli", "--model", "--effort", "--handover"], &["--restart-now", "--yes"]).map_err(|e| (2, e))?;
    let cli = options.remove("--cli").as_deref().and_then(CliKind::parse).filter(|cli| *cli != CliKind::Command)
        .ok_or_else(|| (2, format!("Choose a coding harness with --cli. {USAGE}")))?;
    let model = options.remove("--model");
    let effort = match options.remove("--effort").as_deref() {
        None => HarnessEffort::Keep,
        Some("default") => HarnessEffort::Default,
        Some(level) => {
            let Some(effort) = Effort::parse(level).filter(|effort| supports_effort(cli, model.as_deref(), *effort)) else {
                let names = available_efforts(cli, model.as_deref()).map(Effort::as_str).collect::<Vec<_>>().join(", ");
                return Err((2, format!("Choose {names} or default for --effort with {}.", model.as_deref().unwrap_or(cli.display_name()))));
            };
            HarnessEffort::Set(effort)
        }
    };
    let handover = match options.remove("--handover").as_deref() {
        None => None,
        Some("recorded") => Some(HandoverChoice::Recorded),
        Some("reported") => Some(HandoverChoice::Reported),
        Some("fresh") => Some(HandoverChoice::Fresh),
        Some(_) => return Err((2, "Choose recorded, reported or fresh for --handover.".into())),
    };
    let choice = HarnessChoice { cli, model, effort };
    let restart_now = options.contains_key("--restart-now");
    let yes = options.contains_key("--yes");
    let sock = crate::server::client_socket_path().map_err(|why| (2, why))?;
    let caller = crate::cli::local_caller();
    let call = |request| crate::server::unix_rpc(&sock, &RpcEnvelope { id: 1, caller: caller.clone(), request }).map_err(|why| (1, why));
    let preview = match call(Request::AgentHarnessPreview { tree_id: tree.clone(), handle: handle.clone(), choice: choice.clone() })? {
        RpcReply { ok: true, data: Some(ResponseData::HarnessPreview(preview)), .. } => preview,
        reply if reply.error_code.as_deref() == Some("invalid_json") && reply.error.as_deref().is_some_and(|e| e.contains("unknown variant")) => {
            return Err((1, "This host’s Olo Agent Armada is older. Update it to change an agent’s harness or model.".into()));
        }
        reply => return reply_code(reply, json, false),
    };
    if restart_now && (preview.changes_harness() || !preview.restart_now) {
        return Err((2, if preview.changes_harness() {
            "Changing the harness starts the replacement once you confirm. Leave out --restart-now."
        } else {
            "This model can be set for the agent’s next start. Leave out --restart-now."
        }.into()));
    }
    validate_handover(&preview, handover)?;
    if !json {
        eprintln!("{}", preview_words(handle, &preview, restart_now, handover));
    }
    if !yes {
        if json || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            return Err((2, "Use --yes to confirm this change without a terminal question.".into()));
        }
        eprint!("Make this change? [y/N] ");
        std::io::stderr().flush().map_err(|e| (1, e.to_string()))?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).map_err(|e| (1, e.to_string()))?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            eprintln!("Cancelled");
            return Ok(0);
        }
    }
    let request = Request::harness_change(tree.clone(), handle.clone(), choice, preview, restart_now, handover);
    let choosing = matches!(request, Request::AgentHarnessChangeWithHandover { .. });
    let reply = call(request).map_err(|(code, why)| (code, format!("The change’s result is unknown. Check with oa agent show {tree} {handle}. {why}")))?;
    if choosing && reply.error_code.as_deref() == Some("invalid_json") && reply.error.as_deref().is_some_and(|why| why.contains("unknown variant")) {
        return Err((1, "This host does not support choosing the handover conversation. Update Olo Agent Armada on the host.".into()));
    }
    reply_code(reply, json, true)
}

fn reply_code(reply: RpcReply, json: bool, change: bool) -> Result<i32, (i32, String)> {
    if json {
        println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
    } else if let Some(error) = reply.error.as_deref() {
        eprintln!("error: {error}");
    } else if change && reply.ok {
        println!("Saved");
    } else {
        return Err((1, "Unexpected reply from this host".into()));
    }
    Ok(if reply.ok { 0 } else { 1 })
}

fn validate_handover(preview: &HarnessPreview, choice: Option<HandoverChoice>) -> Result<(), (i32, String)> {
    let Some(choice) = choice else { return Ok(()) };
    if !preview.changes_harness() {
        return Err((2, "--handover is available when changing harnesses.".into()));
    }
    let offered = preview.handover.as_ref().ok_or_else(|| (2, "This host does not support choosing the handover conversation. Update Olo Agent Armada on the host.".into()))?;
    if choice != HandoverChoice::Fresh && offered.readable_id(choice).is_none() {
        return Err((2, "No readable transcript is available for that choice. Choose another conversation or --handover fresh.".into()));
    }
    Ok(())
}

fn preview_words(handle: &str, preview: &HarnessPreview, restart: bool, handover: Option<HandoverChoice>) -> String {
    let settings = |settings: &HarnessSettings| format!("{} ({}, {} effort)", settings.cli.display_name(), settings.model.as_deref().unwrap_or("CLI default"), settings.effort.map_or("default", Effort::as_str));
    let (from, to) = (settings(&preview.source), settings(&preview.target));
    let mut words = if preview.changes_harness() {
        let stop = if preview.running { format!("{handle} stops now. ") } else { String::new() };
        let consequence = match &preview.handover {
            None => "Its old conversation stays readable. The new harness begins a new conversation with a handover.".to_owned(),
            Some(offered) => {
                let chosen = handover.unwrap_or_else(|| offered.default_choice());
                let mut line = match offered.readable_id(chosen) {
                    Some(id) => format!("The new harness starts a new conversation with the transcript {id}. Reminders are kept."),
                    None => "The new harness starts without the old conversation. Reminders are kept.".to_owned(),
                };
                if offered.unsure {
                    line.push_str(" Armada could not confirm which conversation it is in.");
                }
                for (choice, label) in [(HandoverChoice::Recorded, "recorded"), (HandoverChoice::Reported, "reported")] {
                    if let Some(id) = offered.readable_id(choice) {
                        line.push_str(&format!(" --handover {label} selects {id}."));
                    }
                }
                line
            }
        };
        format!("Change {handle} from {from} to {to}? {stop}{consequence}")
    } else if restart {
        format!("Restart {handle} with {to} and resume its conversation?")
    } else {
        format!("Use {to} at {handle}’s next start?")
    };
    for (off, note) in [
        (preview.auto_approve_off, "Auto Approve turns off."),
        (preview.token_pool_off, "Use Token Manager turns off."),
        (preview.account_connectors_off, "Account connectors turn off."),
        (preview.account_connectors_always, "The new harness reads its account’s connectors from its own settings."),
        (preview.removed.provider_account, "The provider account selection will be cleared."),
    ] {
        if off {
            words.push(' ');
            words.push_str(note);
        }
    }
    let removed = &preview.removed;
    if let Some(names) = &removed.flags {
        if names.is_empty() {
            words.push_str(" Armada will remove the custom launch arguments.");
        } else {
            words.push_str(&format!("\nLaunch options to remove · {}", names.join(", ")));
        }
    }
    if !removed.env.is_empty() {
        words.push_str(&format!("\nEnvironment variables to remove · {}", removed.env.join(", ")));
    }
    if removed.allow_rules > 0 {
        words.push_str(&format!("\nAutomatic approval rules to remove · {}", removed.allow_rules));
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::harness_change::{HandoverCandidate, HandoverPreview};

    #[test]
    fn harness_change_cli_uses_fresh_default_and_requires_support_for_explicit_choice() {
        let mut preview = HarnessPreview {
            agent_id: "fixture".into(),
            source: HarnessSettings { cli: CliKind::Antigravity, model: None, effort: None },
            source_reported_model: None,
            target: HarnessSettings { cli: CliKind::Claude, model: None, effort: None },
            running: false,
            restart_now: false,
            auto_approve_off: false,
            token_pool_off: false,
            account_connectors_off: false,
            account_connectors_always: false,
            removed: Default::default(),
            handover: None,
        };
        assert!(validate_handover(&preview, None).is_ok());
        assert!(validate_handover(&preview, Some(HandoverChoice::Fresh)).is_err());
        preview.handover = Some(HandoverPreview {
            recorded: Some(HandoverCandidate { id: "recorded".into(), readable: false }),
            reported: Some(HandoverCandidate { id: "reported".into(), readable: true }),
            unsure: true,
            had_conversation: true,
        });
        assert!(validate_handover(&preview, Some(HandoverChoice::Recorded)).is_err());
        assert!(validate_handover(&preview, Some(HandoverChoice::Reported)).is_ok());
        assert!(validate_handover(&preview, Some(HandoverChoice::Fresh)).is_ok());
        assert!(preview_words("lead", &preview, false, None).contains("starts without the old conversation"));
        assert!(preview_words("lead", &preview, false, Some(HandoverChoice::Reported)).contains("transcript reported"));
    }
    #[test]
    fn harness_fix1_cli_confirmation_cannot_be_accepted_by_an_older_host() {
        #[derive(serde::Deserialize)]
        #[serde(tag = "method", content = "params", rename_all = "snake_case")]
        enum OldRequest {
            AgentHarnessChange {
                #[serde(rename = "tree_id")]
                _tree_id: String,
            },
        }
        let mut preview: HarnessPreview = serde_json::from_value(serde_json::json!({
            "agent_id":"fixture", "source":{"cli":"antigravity"}, "target":{"cli":"claude"},
            "running":false, "restart_now":false, "auto_approve_off":false, "token_pool_off":false, "account_connectors_off":false, "account_connectors_always":false
        }))
        .unwrap();
        let choice = HarnessChoice { cli: CliKind::Claude, model: None, effort: HarnessEffort::Default };
        let request = Request::harness_change("site".into(), "lead".into(), choice.clone(), preview.clone(), false, None);
        assert!(serde_json::from_value::<OldRequest>(serde_json::to_value(request).unwrap()).is_ok());
        preview.handover = Some(HandoverPreview { recorded: Some(HandoverCandidate { id: "recorded".into(), readable: true }), reported: None, unsure: false, had_conversation: true });
        for (handover, expected) in [(Some(HandoverChoice::Fresh), HandoverChoice::Fresh), (None, HandoverChoice::Recorded)] {
            let request = Request::harness_change("site".into(), "lead".into(), choice.clone(), preview.clone(), false, handover);
            assert!(matches!(request, Request::AgentHarnessChangeWithHandover { handover, .. } if handover == expected));
            assert!(serde_json::from_value::<OldRequest>(serde_json::to_value(request).unwrap()).is_err(), "an older host would accept a request it cannot honor");
        }
    }
}
