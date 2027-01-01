//! The otalk pilot apps and their disposable profiles. The executable ships
//! the same editable files that a developer can open from the data tree.

mod profile;

pub use profile::{CLOCK_MS, Profile, SEED, ZONE, seed, seed_large};

use anyhow::{Result, ensure};
use otalk_package::Package;

macro_rules! package {
    ($id:literal, $($module:literal),+ $(,)?) => {
        package!(@from concat!("../../../data/otalk/apps/", $id), $($module),+)
    };
    (@from $folder:expr, $($module:literal),+) => {{
        const MANIFEST: &[u8] = include_bytes!(concat!($folder, "/manifest.json"));
        let package = Package {
            manifest: serde_json::from_slice(MANIFEST)?,
            files: [
                ("catalogs/en.json".into(), include_bytes!(concat!($folder, "/catalogs/en.json")).to_vec()),
                ("catalogs/de.json".into(), include_bytes!(concat!($folder, "/catalogs/de.json")).to_vec()),
                $(($module.into(), include_bytes!(concat!($folder, "/", $module)).to_vec())),+
            ].into(),
        };
        package.validate()?;
        package
    }};
}

fn hours() -> Result<Package> {
    Ok(package!("hours", "app.otalk", "week.otalk", "entry.otalk", "checks.otalk", "spec.md"))
}

macro_rules! billing {
    ($folder:literal) => {
        package!(@from $folder, "app.otalk", "invoice.otalk", "checks.otalk", "spec.md")
    };
}

/// Install in dependency order. Billing needs the schema and offer exported by Hours.
pub fn embedded() -> Result<Vec<Package>> {
    Ok(vec![hours()?, billing!("../../../data/otalk/apps/billing"), package!("notebook", "app.otalk", "files.otalk", "search.otalk", "checks.otalk", "spec.md")])
}

macro_rules! workspace {
    ($folder:expr $(, $module:literal)*) => {
        package!(@from $folder, "app.otalk", "checks.otalk", "spec.md" $(, $module)*,
            "catalogs/es.json", "catalogs/fr.json", "catalogs/hi.json", "catalogs/it.json",
            "catalogs/ja.json", "catalogs/ko.json", "catalogs/nl.json", "catalogs/pt-BR.json",
            "catalogs/ru.json", "catalogs/zh-Hans.json", "catalogs/zh-Hant.json")
    };
}

macro_rules! standalone {
    (@app translated $id:literal $(, $module:literal)*) => {
        workspace!(concat!("../../../data/otalk/apps/", $id) $(, $module)*)
    };
    (@app $id:literal $(, $module:literal)*) => {
        package!($id, "app.otalk", "checks.otalk", "spec.md" $(, $module)*)
    };
    ($($id:literal $(: $catalog:ident)? $(=> [$($extra:literal),+ $(,)?])?),+ $(,)?) => {
        pub const DEMOS: &[&str] = &[$($id),+];

        /// Each demo runs in its own empty profile without grants.
        pub fn demo(id: &str) -> Result<Package> {
            let package = match id {
                $($id => standalone!(@app $($catalog)? $id $(, $($extra),+)?),)+
                _ => anyhow::bail!("Choose a demo from {}.", DEMOS.join(", ")),
            };
            checked_demo(id, package)
        }
    };
}

standalone!(
    "mixer", "departures", "quiz", "convert",
    "rex": translated => ["menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk", "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk", "session.otalk", "vault.otalk"],
    "calculator": translated,
    "pantry" => ["recipes.otalk"],
    "fieldbook" => ["survey.otalk"],
    "clatter",
    "upkeep" => ["jobs.otalk"],
    "sam" => [
        "about.otalk", "animals.otalk", "beach.otalk", "encounters.otalk", "finish.otalk",
        "lab.otalk", "lab-poses.otalk", "treats.otalk", "levels.otalk", "motion.otalk", "sound.otalk", "trail.otalk",
        "treasures.otalk", "assets/sir-samwise.png",
    ],
    "activity": translated, "screenshot": translated, "tracker": translated, "diskusage": translated, "rdp": translated,
    "draw": translated, "recorder": translated, "tables": translated, "compare": translated,
    "databases": translated, "fontbook": translated, "paint": translated,
);

fn checked_demo(id: &str, package: Package) -> Result<Package> {
    let m = &package.manifest;
    ensure!(m.id == id && m.dependencies.is_empty() && m.access.is_empty() && m.operations.is_empty(), "Check the standalone manifest for {id}.");
    Ok(package)
}

/// Compare the complete installed base to the release shipped for its version.
/// The desktop decides which demos may host a native component.
pub fn matches_demo_base(id: &str, base: &Package) -> Result<bool> {
    if base.manifest.id != id || !DEMOS.contains(&id) {
        return Ok(false);
    }
    let archived = match (id, base.manifest.version) {
        ("fieldbook", 1) => package!(@from "../history/fieldbook-v1", "app.otalk", "survey.otalk", "checks.otalk", "spec.md"),
        ("activity", 2) => package!(@from "../history/activity-v2", "app.otalk", "checks.otalk", "spec.md"),
        ("tracker", 2) => package!(@from "../history/tracker-v2", "app.otalk", "checks.otalk", "spec.md"),
        ("diskusage", 2) => package!(@from "../history/diskusage-v2", "app.otalk", "checks.otalk", "spec.md"),
        ("screenshot", 2) => package!(@from "../history/screenshot-v2", "app.otalk", "checks.otalk", "spec.md"),
        ("rdp", 2) => workspace!("../history/rdp-v2"),
        ("rdp", 1) => package!(@from "../history/rdp-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("activity", 1) => package!(@from "../history/activity-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("calculator", 1) => package!(@from "../history/calculator-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("calculator", 2) => package!(@from "../history/calculator-v2", "app.otalk", "checks.otalk", "spec.md"),
        ("diskusage", 1) => package!(@from "../history/diskusage-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("compare", 1) => workspace!("../history/compare-v1"),
        ("compare", 2) => workspace!("../history/compare-v2"),
        ("databases", 1) => workspace!("../history/databases-v1"),
        ("databases", 2) => workspace!("../history/databases-v2"),
        ("databases", 3) => workspace!("../history/databases-v3"),
        ("draw", 1) => workspace!("../history/draw-v1"),
        ("draw", 2) => workspace!("../history/draw-v2"),
        ("fontbook", 1) => workspace!("../history/fontbook-v1"),
        ("fontbook", 2) => workspace!("../history/fontbook-v2"),
        ("paint", 1) => workspace!("../history/paint-v1"),
        ("paint", 2) => workspace!("../history/paint-v2"),
        ("recorder", 1) => workspace!("../history/recorder-v1"),
        ("recorder", 2) => workspace!("../history/recorder-v2"),
        ("tables", 1) => workspace!("../history/tables-v1"),
        ("tables", 2) => workspace!("../history/tables-v2"),
        ("rex", 1) => package!(@from "../history/rex-v1", "app.otalk", "checks.otalk", "spec.md",
            "menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk",
            "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk"),
        ("rex", 2) => package!(@from "../history/rex-v2", "app.otalk", "checks.otalk", "spec.md",
            "menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk",
            "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk"),
        ("rex", 4) => workspace!(
            "../history/rex-v4",
            "menus.otalk",
            "navigation.otalk",
            "panes.otalk",
            "status.otalk",
            "preferences.otalk",
            "commands.otalk",
            "keys.otalk",
            "hosts.otalk",
            "themes.otalk",
            "quick-terminal.otalk",
            "diagnostics.otalk",
            "session.otalk"
        ),
        ("rex", 3) => package!(@from "../history/rex-v3", "app.otalk", "checks.otalk", "spec.md",
            "menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk",
            "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk", "session.otalk"),
        ("screenshot", 1) => package!(@from "../history/screenshot-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("tracker", 1) => package!(@from "../history/tracker-v1", "app.otalk", "checks.otalk", "spec.md"),
        _ => return Ok(*base == demo(id)?),
    };
    Ok(*base == checked_demo(id, archived)?)
}

/// Deskbar and App Update use the same package for each bundled app.
pub fn bundled_release(id: &str) -> Result<Option<Package>> {
    if DEMOS.contains(&id) {
        return demo(id).map(Some);
    }
    Ok(embedded()?.into_iter().find(|p| p.manifest.id == id))
}

/// Check the publisher’s original files before launching or updating an app.
pub fn matches_bundled_base(id: &str, base: &Package) -> Result<bool> {
    if base.manifest.id != id {
        return Ok(false);
    }
    let version = base.manifest.version;
    match id {
        "hours" if (1..=4).contains(&version) => Ok(*base == hours_release(version)?),
        // The first six pilots and pilots 7 through 9 shipped different
        // Billing sources under the same version number.
        "billing" if version == 1 => Ok(*base == billing!("../history/billing-v1") || *base == billing!("../history/billing-v1-r1")),
        "billing" if version == 2 => Ok(*base == billing!("../history/billing-v2")),
        "billing" | "notebook" => Ok(embedded()?.contains(base)),
        _ => matches_demo_base(id, base),
    }
}

/// The samples command exports both the shared profile and the standalone demos.
pub fn samples() -> Result<Vec<Package>> {
    let mut apps = embedded()?;
    for id in DEMOS {
        apps.push(demo(id)?);
    }
    Ok(apps)
}

/// A layer travels on its own. Each pair contains its ID and its complete source.
pub fn layers() -> Vec<(&'static str, &'static str)> {
    vec![
        ("weekly-totals", include_str!("../../../data/otalk/layers/weekly-totals.otalk")),
        ("section-counts", include_str!("../../../data/otalk/layers/section-counts.otalk")),
        ("entry-count", include_str!("../../../data/otalk/layers/entry-count.otalk")),
    ]
}

pub fn demo_layers() -> [(&'static str, &'static str); 14] {
    [
        ("sam-trails", include_str!("../../../data/otalk/layers/sam-trails.otalk")),
        ("activity-pulse", include_str!("../../../data/otalk/layers/activity-pulse.otalk")),
        ("compare-focus", include_str!("../../../data/otalk/layers/compare-focus.otalk")),
        ("database-workbench", include_str!("../../../data/otalk/layers/database-workbench.otalk")),
        ("diskusage-monitor", include_str!("../../../data/otalk/layers/diskusage-monitor.otalk")),
        ("draw-diagrams", include_str!("../../../data/otalk/layers/draw-diagrams.otalk")),
        ("folder-inspection", include_str!("../../../data/otalk/layers/folder-inspection.otalk")),
        ("font-proofs", include_str!("../../../data/otalk/layers/font-proofs.otalk")),
        ("paint-presets", include_str!("../../../data/otalk/layers/paint-presets.otalk")),
        ("rdp-viewer", include_str!("../../../data/otalk/layers/rdp-viewer.otalk")),
        ("recorder-dialogue", include_str!("../../../data/otalk/layers/recorder-dialogue.otalk")),
        ("rex-swatches", include_str!("../../../data/otalk/layers/rex-swatches.otalk")),
        ("screenshot-copy", include_str!("../../../data/otalk/layers/screenshot-copy.otalk")),
        ("tables-analysis", include_str!("../../../data/otalk/layers/tables-analysis.otalk")),
    ]
}

/// Keep the first three Hours releases byte for byte. The original pilot
/// derived versions 1 and 2 from version 3 by changing the week module.
pub fn hours_release(version: u32) -> Result<Package> {
    if version == 4 {
        return hours();
    }
    ensure!((1..=3).contains(&version), "Choose an Hours version from 1 through 4.");
    let mut package = package!(@from "../history/hours-v3", "app.otalk", "week.otalk", "entry.otalk", "checks.otalk", "spec.md");
    package.manifest.version = version;
    if version < 3 {
        let mut source = str::from_utf8(&package.files["week.otalk"])?.to_owned();
        ensure!(source.contains("fn week(") && source.contains("in week("), "The grouping function changed.");
        source = source.replace("week(", "dailyGroups(");
        if version == 1 {
            let boundary = "let next = day.plus(days: 1).start";
            ensure!(source.contains(boundary), "The day boundary calculation changed.");
            source = source.replace(boundary, "let next = day.start + 24h");
        }
        package.files.insert("week.otalk".into(), source.into_bytes());
    }
    Ok(package)
}
