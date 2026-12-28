//! Rebuild the carried daemon when its local crates or embedded files change.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[path = "../../../crates/armadad-carried/src/inputs.rs"]
mod inputs;

fn manifest(dir: &Path) -> toml::Table {
    toml::from_str(&std::fs::read_to_string(dir.join("Cargo.toml")).unwrap()).unwrap()
}

fn required_inputs(daemon: PathBuf) -> BTreeSet<PathBuf> {
    let root = daemon.ancestors().nth(2).unwrap().to_owned();
    let workspace = manifest(&root);
    let shared = workspace["workspace"]["dependencies"].as_table().unwrap();
    // These inputs live outside the crates' source trees.
    let mut required = BTreeSet::from(
        [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".claude/skills/olo-agent-armada/SKILL.md",
            "apps/screen/SKILL.md",
            "crates/armada-proto/kinds",
            "data/words",
            "data/systemd/olo-agent-armada-vault.service",
            "data/sysusers/olo-agent-armada-vault.conf",
            "vendor/ghostty-vt/include",
            "vendor/ghostty-vt/lib/x86_64-linux-musl/libghostty-vt.a",
            "vendor/ghostty-vt/lib/aarch64-linux-musl/libghostty-vt.a",
        ]
        .map(PathBuf::from),
    );
    let mut pending = vec![daemon];
    while let Some(dir) = pending.pop() {
        let local = dir.strip_prefix(&root).unwrap();
        if !required.insert(local.join("Cargo.toml")) {
            continue;
        }
        required.insert(local.join("src"));
        let package = manifest(&dir);
        let script = match package["package"].get("build") {
            Some(toml::Value::String(path)) => Some(path.as_str()),
            Some(toml::Value::Boolean(false)) => None,
            Some(toml::Value::Boolean(true)) => Some("build.rs"),
            _ => dir.join("build.rs").is_file().then_some("build.rs"),
        };
        if let Some(script) = script {
            required.insert(local.join(script));
        }

        // Follow build and runtime dependencies on both host architectures.
        // Test dependencies alone never change the executable we ship.
        let targets = package.get("target").and_then(toml::Value::as_table).into_iter().flat_map(|table| table.values()).filter_map(toml::Value::as_table);
        for section in std::iter::once(&package).chain(targets) {
            for kind in ["dependencies", "build-dependencies"] {
                let Some(deps) = section.get(kind).and_then(toml::Value::as_table) else { continue };
                for (name, spec) in deps {
                    let inherited = spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                    let (base, spec) = if inherited { (&root, &shared[name]) } else { (&dir, spec) };
                    if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                        pending.push(base.join(path).canonicalize().unwrap());
                    }
                }
            }
        }
    }

    required
}

#[test]
fn the_carried_daemon_watches_every_local_dependency() {
    let required = required_inputs(Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().unwrap());
    let watched: BTreeSet<_> = inputs::WATCHED.iter().map(PathBuf::from).collect();
    let missing: Vec<_> = required.difference(&watched).collect();
    assert!(missing.is_empty(), "carried daemon build ignores {missing:?}");
}

#[test]
fn the_manifest_can_name_or_disable_the_build_script() {
    let root = tempfile::tempdir().unwrap();
    let daemon = root.path().join("apps/armadad");
    std::fs::create_dir_all(&daemon).unwrap();
    std::fs::write(root.path().join("Cargo.toml"), "[workspace.dependencies]").unwrap();
    std::fs::write(daemon.join("build.rs"), "").unwrap();
    std::fs::write(daemon.join("prepare.rs"), "").unwrap();
    for (build, expected) in [("build = 'prepare.rs'", Some("prepare.rs")), ("build = false", None), ("build = true", Some("build.rs")), ("", Some("build.rs"))] {
        std::fs::write(daemon.join("Cargo.toml"), format!("[package]\n{build}")).unwrap();
        let required = required_inputs(daemon.clone());
        for path in ["build.rs", "prepare.rs"] {
            assert_eq!(required.contains(&Path::new("apps/armadad").join(path)), expected == Some(path), "{build} with {path}");
        }
    }
}

#[test]
fn omitting_an_embedded_input_is_detected() {
    let required = required_inputs(Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().unwrap());
    for file in ["Cargo.lock", "rust-toolchain.toml", "data/words", "data/systemd/olo-agent-armada-vault.service", "data/sysusers/olo-agent-armada-vault.conf"] {
        let watched: BTreeSet<_> = inputs::WATCHED.iter().copied().filter(|path| *path != file).map(PathBuf::from).collect();
        assert_eq!(required.difference(&watched).collect::<Vec<_>>(), [Path::new(file)], "the guard missed {file}");
    }
}
