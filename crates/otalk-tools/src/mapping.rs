//! The host can describe provider types without opening an account.
//! A proposed mapping adds one module to a draft and leaves grants alone.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use otalk_lang::{Program, files, parse::parse, types::Type};
use otalk_package::Draft;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::changes::Changes;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    version: u16,
    kind: String,
    fields: Vec<Field>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    ty: Type,
    about: String,
    writable: bool,
}

#[derive(Default)]
pub(crate) struct Catalog {
    providers: Vec<Provider>,
    hashes: BTreeMap<String, String>,
}

impl Catalog {
    pub fn new(schemas: impl Serialize) -> Result<Self> {
        let providers: Vec<Provider> = serde_json::from_value(serde_json::to_value(schemas)?)?;
        let mut hashes = BTreeMap::new();
        for provider in &providers {
            let hash = hex::encode(Sha256::digest(serde_json::to_vec(provider)?));
            ensure!(hashes.insert(provider.kind.clone(), hash).is_none(), "Two providers describe the kind {}.", provider.kind);
        }
        Ok(Self { providers, hashes })
    }

    pub fn describe(&self, mut discovery: Value) -> Value {
        discovery["provider_schemas"] = json!(self.providers);
        discovery
    }

    pub fn hashes(&self, p: &Program) -> BTreeMap<String, String> {
        p.types.records.iter().filter(|r| r.shared).filter_map(|r| self.hashes.get(&*r.name).map(|hash| (r.name.to_string(), hash.clone()))).collect()
    }
}

pub(crate) fn propose(live: &Draft, lens: &str) -> Result<(Changes, Value)> {
    let lens = lens.trim();
    ensure!(lens.len() <= 1400, "Use at most 1400 bytes so the permission window can show the whole lens.");
    let (file, errors) = parse(lens);
    let mapping = file.lenses.first().context("Supply one lens declaration.")?;
    ensure!(
        errors.is_empty() && file.lenses.len() == 1 && mapping.at.of(lens) == lens && !lens.lines().any(|s| s.trim_start().starts_with("//")),
        "Submit one lens without additional definitions or comment lines."
    );
    let path = files::for_group(&format!("mapping-{}", mapping.name.text), false);
    ensure!(!live.base.files.contains_key(&path), "The app already contains {path}. Review the existing mapping before replacing it.");
    let changes = Changes { base: live.expected.clone().context("Install the app first.")?, mapping: true, files: BTreeMap::from([(path.clone(), format!("{lens}\n"))]), ..Default::default() };
    let details = json!({
        "from":mapping.from.text.as_ref(), "to":mapping.name.text.as_ref(), "path":path,
        "alternative":"Discard this draft to keep the kinds separate."
    });
    Ok((changes, details))
}
