use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use otalk_lang::files::{self, APP, CHECKS};
use serde::{Deserialize, Serialize};

use crate::{Files, app_id, archive, compatible, label};

pub const FORMAT: u32 = 1;
pub const HOST: u32 = 1;
const MANIFEST: &str = "manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub id: String,
    pub publisher: String,
    pub version: u32,
    pub host: [u32; 2],
    pub entry: String,
    pub name: String,
    pub icon: String,
    pub operations: Vec<String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, u32>,
    #[serde(default)]
    pub access: Vec<String>,
    #[serde(default)]
    pub assets: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Inspection {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: u32,
    pub host: [u32; 2],
    pub dependencies: BTreeMap<String, u32>,
    pub access: Vec<String>,
    pub operations: Vec<String>,
    pub files: BTreeMap<String, usize>,
    pub sha256: String,
    pub base: Option<[u32; 2]>,
    pub requires: Vec<String>,
    pub settings: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub manifest: Manifest,
    /// The manifest is stored separately to avoid two editable copies.
    pub files: Files,
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.format == FORMAT, "This host reads package format {FORMAT}. The package uses {}.", self.format);
        app_id(&self.id)?;
        label(&self.name, "the app")?;
        label(&self.publisher, "the publisher")?;
        ensure!(self.version > 0, "Package versions start at 1.");
        compatible(self.host, HOST, "host API")?;
        ensure!(self.entry == APP, "The entry module must be {APP}.");
        archive::safe_name(&self.icon)?;
        for feature in &self.features {
            ensure!(matches!(feature.as_str(), "layers" | "checks" | "offers" | "lenses"), "Unsupported required feature {feature:?}.");
        }
        for (id, version) in &self.dependencies {
            app_id(id)?;
            ensure!(id != &self.id && *version > 0, "Invalid dependency {id} at version {version}.");
        }
        for names in [&self.operations, &self.access, &self.features, &self.assets] {
            let mut seen = BTreeSet::new();
            for name in names {
                label(name, "the declaration")?;
                ensure!(seen.insert(name), "Duplicate declaration {name:?}.");
            }
        }
        Ok(())
    }
}

pub(crate) fn check_assets<'a>(names: &[String], files: impl Iterator<Item = &'a String>) -> Result<()> {
    let actual: BTreeSet<_> = files.filter(|p| p.starts_with("assets/")).collect();
    for name in names {
        ensure!(actual.contains(name), "The package needs the missing asset {name}.");
    }
    ensure!(actual.len() == names.len() && names.iter().collect::<BTreeSet<_>>().len() == names.len(), "List every asset once in the manifest.");
    Ok(())
}

impl Package {
    /// A small, editable app with two checks against what the person sees.
    pub fn create(id: &str, name: &str, publisher: &str) -> Result<Self> {
        app_id(id)?;
        let manifest = Manifest {
            format: FORMAT,
            id: id.into(),
            publisher: publisher.into(),
            version: 1,
            host: [HOST; 2],
            entry: APP.into(),
            name: name.into(),
            icon: "otalk-counter".into(),
            operations: vec![],
            dependencies: BTreeMap::new(),
            access: vec![],
            assets: vec![],
            features: vec![],
        };
        manifest.validate()?;
        let language_name = format!("{}{}", id[..1].to_ascii_uppercase(), id[1..].replace('-', "_"));
        let source = format!(
            r#"app {language_name} {{
    icon "otalk-counter"
    state count = 0

    // @id increment
    action increment() for line countUp {{ count += 1 }}
    // @end

    view {{
        Panel() for line countUp {{
            Text("{{count}}", name: "total", style: .figure, subject: .counter)
            ActionBar() {{
                Button("Add one", press: () => increment())
            }}
            // @anchor buttons
        }}
    }}
}}
"#
        );
        let checks = r#"check countUp "Add one" {
    click("Add one")
    expect screen.number("total") == 1
}
check countUp "Opening the app leaves the count at zero" {
    expect screen.number("total") == 0
}
"#;
        let spec = format!("# {name}\nCount button presses.\n\n## How it works\n- Add one increases the count by one. {{countUp}}\n");
        let files = BTreeMap::from([
            (APP.into(), source.into_bytes()),
            (CHECKS.into(), checks.as_bytes().to_vec()),
            ("spec.md".into(), spec.into_bytes()),
            ("catalogs/en.json".into(), br#"{"add":"Add one"}"#.to_vec()),
            ("fixtures/start.json".into(), br#"{"rows":{},"settings":{}}"#.to_vec()),
        ]);
        Ok(Self { manifest, files })
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let files = if path.is_dir() { archive::from_dir(path)? } else { archive::decode(&archive::read(path, archive::MAX_ARCHIVE)?)? };
        Self::from_files(files).with_context(|| format!("Cannot open {}", path.display()))
    }

    pub(crate) fn from_files(mut files: Files) -> Result<Self> {
        let bytes = files.remove(MANIFEST).context("The package has no manifest.json.")?;
        ensure!(bytes.len() <= 64 * 1024, "The manifest exceeds 64 KiB.");
        let manifest = serde_json::from_slice(&bytes).context("Cannot read manifest.json")?;
        let package = Self { manifest, files };
        package.validate()?;
        Ok(package)
    }

    pub fn validate(&self) -> Result<()> {
        self.manifest.validate()?;
        archive::check_files(&self.files)?;
        for name in [APP, CHECKS, "spec.md"] {
            ensure!(self.files.contains_key(name), "The package needs {name}.");
        }
        ensure!(!self.files[APP].is_empty(), "Add the app declaration to {APP}.");
        let mut code_bytes = 0;
        for (name, data) in &self.files {
            if name.starts_with("assets/") {
                continue;
            }
            let text = str::from_utf8(data).with_context(|| format!("Save {name} as UTF-8"))?;
            if name == APP || name == CHECKS || files::is_name(name) {
                ensure!(files::split(text, name).len() == 1, "Keep each module in its own file. {name} contains a second file header.");
                code_bytes += data.len();
            } else if name.starts_with("fixtures/") || name.starts_with("catalogs/") {
                ensure!(name.ends_with(".json"), "Save {name} as JSON.");
                serde_json::from_slice::<serde_json::Value>(data).with_context(|| format!("Cannot read {name}"))?;
            } else {
                ensure!(name == "spec.md", "The package contains an unexpected file, {name}.");
                ensure!(data.len() <= archive::MAX_SOURCE, "Shorten spec.md.");
            }
        }
        ensure!(code_bytes <= archive::MAX_SOURCE, "The source and checks exceed {} bytes.", archive::MAX_SOURCE);
        check_assets(&self.manifest.assets, self.files.keys())?;
        let icon = &self.manifest.icon;
        ensure!(!icon.contains('/') || self.manifest.assets.contains(icon), "The package has no icon named {icon}.");
        Ok(())
    }

    /// Plain-language additions and edits to the published rules. A translation
    /// belongs to a rule only while its English catalog entry matches the rule.
    pub fn release_notes(&self, previous: &Package, language: &str) -> Vec<String> {
        fn rules(package: &Package) -> impl Iterator<Item = otalk_spec::Line> + '_ {
            package
                .files
                .get("spec.md")
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().strip_prefix("- ").or_else(|| line.trim().strip_prefix("* ")))
                .filter(|line| line.len() <= 1024)
                .take(otalk_spec::MOST)
                .map(otalk_spec::Line::read)
        }
        fn prose(text: &str) -> bool {
            !text.trim().is_empty() && text.len() <= 1024 && !text.contains(['`', '{', '}']) && !text.contains(char::is_control)
        }
        if self.files.get("spec.md") == previous.files.get("spec.md") {
            return Vec::new();
        }
        let catalog = |locale: &str| self.files.get(&format!("catalogs/{locale}.json")).and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(bytes).ok()).unwrap_or_default();
        let translation = (language != "en").then(|| (catalog("en"), catalog(language)));
        let mut known = rules(previous).map(|line| line.words()).collect::<BTreeSet<_>>();
        let mut notes = Vec::new();
        let mut remaining = 12 * 1024_usize;
        for line in rules(self) {
            let words = line.words();
            if !prose(&words) || !known.insert(words.clone()) {
                continue;
            }
            let translated = translation.as_ref().and_then(|(english, local)| {
                let key = format!("spec.{}", line.id);
                if line.id.is_empty() || english.get(&key)? != &words {
                    return None;
                }
                local.get(&key).filter(|entry| prose(entry)).cloned()
            });
            let entry = translated.unwrap_or(words);
            let Some(left) = remaining.checked_sub(entry.len()) else { break };
            remaining = left;
            notes.push(entry);
        }
        notes
    }

    pub(crate) fn all_files(&self) -> Result<Files> {
        self.validate()?;
        let mut files = self.files.clone();
        let manifest = serde_json::to_vec_pretty(&self.manifest)?;
        ensure!(manifest.len() <= 64 * 1024, "The manifest exceeds 64 KiB.");
        files.insert(MANIFEST.into(), manifest);
        archive::check_files(&files)?;
        Ok(files)
    }

    pub(crate) fn bytes(&self) -> Result<Vec<u8>> {
        archive::encode(&self.all_files()?)
    }

    pub fn write_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        archive::write_dir(path.as_ref(), &self.all_files()?)
    }

    pub fn inspect(&self) -> Result<Inspection> {
        let m = &self.manifest;
        let files = self.all_files()?;
        Ok(Inspection {
            kind: "app".into(),
            base: None,
            requires: Vec::new(),
            settings: BTreeMap::new(),
            id: m.id.clone(),
            name: m.name.clone(),
            publisher: m.publisher.clone(),
            version: m.version,
            host: m.host,
            dependencies: m.dependencies.clone(),
            operations: m.operations.clone(),
            access: m.access.clone(),
            files: files.iter().map(|(name, b)| (name.clone(), b.len())).collect(),
            sha256: archive::digest(&archive::encode(&files)?),
        })
    }
}

impl Package {
    pub(crate) fn identities(&self) -> Result<BTreeSet<String>> {
        let effective = self.effective(&[])?;
        let mut out = BTreeSet::new();
        for line in effective.source.lines().map(str::trim) {
            for (tag, kind) in [("// @id ", "definition"), ("// @anchor ", "anchor")] {
                if let Some(id) = line.strip_prefix(tag) {
                    ensure!(out.insert(format!("{kind}:{id}")), "Duplicate {kind} ID {id}.");
                }
            }
        }
        for rule in otalk_spec::Spec::read(&effective.spec).lines() {
            ensure!(out.insert(format!("rule:{}", rule.id)), "Duplicate rule ID {}.", rule.id);
        }
        Ok(out)
    }
}
