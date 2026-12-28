//! Source packages, personal layers and saved revisions for otalk.
//!
//! Call these operations on a worker. Opening a package reads and validates
//! its files. Only the host can approve an activation or grant access.

mod archive;
mod layer;
mod package;
mod plan;
mod registry;
mod share;
mod upgrade;

pub use archive::{MAX_ARCHIVE, MAX_BYTES, MAX_DEPTH, MAX_FILE, MAX_FILES};
pub use layer::{Change, Effective, Layer, LayerInfo, LayerProblem};
pub use package::{FORMAT, HOST, Inspection, Manifest, Package};
pub use plan::{LayerAction, LayerConflict, LayerPlan};
pub use registry::{Candidate, Comparison, Consumer, Diagnosis, Draft, Event, Finish, Issue, LiveInputs, Phase, Proof, Receipt, Registry, SourcePreview, coordinate_activation, observe_live_inputs};
pub use share::{Choice, Conflict, Preview, Review, inspect_bytes};
pub use upgrade::Proposal;

use std::collections::BTreeMap;

use anyhow::{Result, ensure};

type Files = BTreeMap<String, Vec<u8>>;

fn slug(id: &str) -> Result<()> {
    ensure!(
        (1..=48).contains(&id.len()) && id.as_bytes()[0].is_ascii_lowercase() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Use an ID of at most 48 lowercase letters, digits or hyphens, starting with a letter."
    );
    Ok(())
}

fn app_id(id: &str) -> Result<()> {
    slug(id)?;
    ensure!(!matches!(id, "backups" | "records" | "registry"), "The profile reserves the ID {id}.");
    Ok(())
}

fn label(value: &str, field: &str) -> Result<()> {
    ensure!(!value.trim().is_empty() && value.len() <= 256 && !value.contains(char::is_control), "Give {field} a name of 1 to 256 bytes without control characters.");
    Ok(())
}

fn compatible([lo, hi]: [u32; 2], version: u32, what: &str) -> Result<()> {
    ensure!(lo > 0 && (lo..=hi).contains(&version), "This source needs {what} {lo} through {hi}. This installation has {version}.");
    Ok(())
}
