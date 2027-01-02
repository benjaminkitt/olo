//! A local editing client for one explicitly selected otalk profile.
//!
//! The client can read package source and run checks with synthetic data.
//! It cannot grant access or read personal records. Run requests on a worker.

#![forbid(unsafe_code)]

mod changes;
mod client;
mod inspect;
mod journal;
mod mapping;
mod protocol;
pub mod requests;
mod reviews;
mod trial;
mod update;
mod validation;
pub mod work;

use anyhow::{Result, ensure};
use otalk_package::{Draft, Package, Registry};

pub use client::Client;
pub use protocol::{Edit, Event, Operation, PreviewList, PreviewPosition, PreviewSide, Problem, ReplyExample, Request, Response, ReviewKind, UpdateChoice, UpdateSide, VERSION, schema};
pub use validation::{
    Measurements, PreparedPreview, Validation, activate, activate_measured, activate_reviewed, activate_watched, activate_watched_measured, compile, compile_with_imports, dependencies, interfaces,
    prepare_preview, prepare_trial, validate,
};

/// The language name and the package ID are independent of the display name.
pub fn create(name: &str, publisher: &str) -> Result<Package> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("Cannot assign an app ID. {error}"))?;
    let id = format!("app-{:032x}", u128::from_le_bytes(random));
    Package::create(&id, name, publisher)
}

/// Load an isolated window's proposal against its original active base.
/// Historical source inspection can use Registry::load and Registry::revision.
pub fn candidate(registry: &Registry, app: &str, draft_id: &str, base: &str) -> Result<Draft> {
    let draft = registry.load(app, draft_id)?;
    ensure!(draft.expected.as_deref() == Some(base), "This draft belongs to a different revision.");
    let current = registry.status(app)?;
    ensure!(current.installed && current.revision == base, "The app changed. Review the new revision before opening this draft.");
    Ok(draft)
}

pub fn guide(topic: &str) -> String {
    match topic {
        "change" => include_str!("change.md").into(),
        "update" => include_str!("update.md").into(),
        "layers" => include_str!("layers.md").into(),
        "calculator" | "deskcalc" => include_str!("calculator.md").into(),
        "documents" => include_str!("documents.md").into(),
        "rex" => include_str!("rex.md").into(),
        role if role.eq_ignore_ascii_case("VaultPage") => format!(
            "Use screen.names(\"VaultPage\") in a check for the declared tab order. The control is VaultNavigation. In Rex, replace vault-tabs to change the order.\n\n{}",
            otalk_lang::guide::look_up("VaultNavigation")
        ),
        role if role.eq_ignore_ascii_case("VaultDuration") => format!(
            "Use screen.names(\"VaultDuration\") in a check for the minute choices, then `custom` and `always` when offered. The control is VaultLifetime.\n\n{}",
            otalk_lang::guide::look_up("VaultLifetime")
        ),
        "api" => serde_json::to_string_pretty(&schema()).expect("schema"),
        "start" | "" => concat!(include_str!("guide.md"), "\n", include_str!("calculator.md")).into(),
        "language" => otalk_lang::guide::whole(),
        _ => otalk_lang::guide::topic(topic).unwrap_or_else(|| otalk_lang::guide::look_up(topic)),
    }
}
