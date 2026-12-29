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

/// Install in dependency order. Billing needs the schema and offer exported by Hours.
pub fn embedded() -> Result<Vec<Package>> {
    Ok(vec![hours()?, package!("billing", "app.otalk", "invoice.otalk", "checks.otalk", "spec.md"), package!("notebook", "app.otalk", "files.otalk", "search.otalk", "checks.otalk", "spec.md")])
}

macro_rules! standalone {
    ($($id:literal $(=> [$($extra:literal),+ $(,)?])?),+ $(,)?) => {
        pub const DEMOS: &[&str] = &[$($id),+];

        /// Each demo runs in its own empty profile without grants.
        pub fn demo(id: &str) -> Result<Package> {
            let package = match id {
                $($id => package!($id, "app.otalk", "checks.otalk", "spec.md" $(, $($extra),+)?),)+
                _ => anyhow::bail!("Choose a demo from {}.", DEMOS.join(", ")),
            };
            checked_demo(id, package)
        }
    };
}

standalone!(
    "mixer", "departures", "quiz", "convert", "diskusage", "tracker", "activity",
    "rex" => ["menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk", "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk"],
    "calculator", "screenshot",
    "pantry" => ["recipes.otalk"],
    "fieldbook" => ["survey.otalk"],
    "clatter",
    "upkeep" => ["jobs.otalk"],
    "sam" => [
        "about.otalk", "animals.otalk", "beach.otalk", "encounters.otalk", "finish.otalk",
        "lab.otalk", "lab-poses.otalk", "treats.otalk", "levels.otalk", "motion.otalk", "sound.otalk", "trail.otalk",
        "treasures.otalk", "assets/sir-samwise.png",
    ],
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
        ("activity", 1) => package!(@from "../history/activity-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("calculator", 1) => package!(@from "../history/calculator-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("diskusage", 1) => package!(@from "../history/diskusage-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("rex", 1) => package!(@from "../history/rex-v1", "app.otalk", "checks.otalk", "spec.md",
            "menus.otalk", "navigation.otalk", "panes.otalk", "status.otalk", "preferences.otalk", "commands.otalk",
            "keys.otalk", "hosts.otalk", "themes.otalk", "quick-terminal.otalk", "diagnostics.otalk"),
        ("screenshot", 1) => package!(@from "../history/screenshot-v1", "app.otalk", "checks.otalk", "spec.md"),
        ("tracker", 1) => package!(@from "../history/tracker-v1", "app.otalk", "checks.otalk", "spec.md"),
        _ => return Ok(*base == demo(id)?),
    };
    Ok(*base == checked_demo(id, archived)?)
}

/// Compare the published package before opening it from Deskbar. This
/// also covers sample apps that never request a native component.
pub fn matches_bundled_base(id: &str, base: &Package) -> Result<bool> {
    if base.manifest.id != id {
        return Ok(false);
    }
    let version = base.manifest.version;
    match id {
        "hours" if (1..=4).contains(&version) => Ok(*base == hours_release(version)?),
        "fieldbook" if version == 1 => Ok(*base == package!(@from "../history/fieldbook-v1", "app.otalk", "survey.otalk", "checks.otalk", "spec.md")),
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

pub fn demo_layers() -> [(&'static str, &'static str); 1] {
    [("sam-trails", include_str!("../../../data/otalk/layers/sam-trails.otalk"))]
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
