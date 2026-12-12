//! `olo-pool-host put-back`, run as a person runs it (every folder of its
//! own, in scratch), with a record of the clients' settings that can't be
//! read: it refuses, says where the record's fault is and never what it
//! holds, and leaves the record and the clients' settings as they are.
//! Until 2026-12-09 it found nothing to put back, left Claude Code and
//! Codex pointed at the pool's proxy, and wrote an empty record over the
//! one that held what they had before (found-8).

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{path::Path, process::Command};

#[test]
fn put_back_leaves_a_record_it_cant_read_and_the_clients_as_they_are() {
    let dir = test_dir::new("olo-pool-put-back-");
    let at = |p: &str| dir.path().join(p);
    for d in ["home/.claude", "home/.codex", "config/olo", "state", "cache", "data", "run"] {
        std::fs::create_dir_all(at(d)).unwrap();
    }
    std::fs::set_permissions(at("run"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    // (Pointed at the pool, as a pool here left them; the record of what
    // they had before, dana's proxy and its password, broken mid-line.)
    let claude = b"{\n  \"env\": {\n    \"HTTPS_PROXY\": \"http://127.0.0.1:17892\",\n    \"NO_PROXY\": \"localhost,127.0.0.1,::1\"\n  }\n}\n";
    let codex = b"HTTPS_PROXY=http://127.0.0.1:17892\nNO_PROXY=localhost,127.0.0.1,::1\n";
    let record = b"{\n  \"claude\": {\n    \"HTTPS_PROXY\": \"http://dana:s3cret-made-up@proxy.example:3128\"\n    \"NO_PROXY\": null\n  }\n}\n";
    std::fs::write(at("home/.claude/settings.json"), claude).unwrap();
    std::fs::write(at("home/.codex/.env"), codex).unwrap();
    std::fs::write(at("config/olo/pool-clients.json"), record).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_olo-pool-host"))
        .arg("put-back")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", at("home"))
        .env("XDG_CONFIG_HOME", at("config"))
        .env("XDG_STATE_HOME", at("state"))
        .env("XDG_CACHE_HOME", at("cache"))
        .env("XDG_DATA_HOME", at("data"))
        .env("XDG_RUNTIME_DIR", at("run"))
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "refused: {said}");
    let path = at("config/olo/pool-clients.json").display().to_string();
    assert!(said.contains(&format!("The Token Pool’s record of your clients’ settings, {path}, isn’t JSON at line 4 column 5")), "{said}");
    assert!(!said.contains("s3cret") && !said.contains("dana"), "what the record holds is never said: {said}");
    let same = |p: &str, b: &[u8]| assert_eq!(std::fs::read(at(p)).unwrap(), b, "{p} as it was");
    same("config/olo/pool-clients.json", record);
    same("home/.claude/settings.json", claude);
    same("home/.codex/.env", codex);
    let beside: Vec<String> = std::fs::read_dir(at("config/olo")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n != "pool-clients.lock").collect();
    assert_eq!(beside, ["pool-clients.json"], "nothing new beside it");
    assert!(!Path::new(&at("home/.bashrc")).exists());
}
