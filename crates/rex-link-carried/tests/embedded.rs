use olo_rex_link_carried::BUILDS;

/// Run before Jato removes its private target directory. Check the
/// bytes compiled into this library, even with other builds present.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
#[ignore = "live: invokes the native carried agent and checks its protocol"]
fn embedded_helper_answers_for_agents() {
    let machine = std::env::consts::ARCH;
    let build = BUILDS.iter().find(|b| b.machines.contains(&machine)).unwrap();
    let path = std::path::Path::new(env!("OUT_DIR")).join(format!("olo-rex-link-{machine}"));
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.is_empty() && bytes == build.bytes);
    let result = std::process::Command::new("/usr/bin/python3").args(["-IB", "../../tools/dev/rex-carried-check", "--helper"]).arg(path).status().unwrap();
    assert!(result.success());
}
