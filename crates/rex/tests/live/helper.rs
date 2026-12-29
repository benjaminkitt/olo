//! Match the private server's own CLI to its control replies. Keep every
//! helper away from installed services and the caller's configuration.
use super::*;
use std::{os::unix::fs::FileTypeExt, path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

async fn cli(binary: &Path, socket: &Path, args: &[&str]) -> Result<Value> {
    assert!(binary.is_absolute() && binary.symlink_metadata()?.is_file());
    assert!(socket.is_absolute() && socket.symlink_metadata()?.file_type().is_socket());
    let mut process = Command::new("/usr/bin/bwrap");
    process
        .env_clear()
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--tmpfs",
            "/run",
            "--dir",
            "/home/test",
            "--chdir",
            "/home/test",
            "--setenv",
            "HOME",
            "/home/test",
            "--setenv",
            "PATH",
            "/work",
            "--setenv",
            "XDG_RUNTIME_DIR",
            "/run",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind",
        ])
        .arg(binary)
        .args(["/work/rex", "--ro-bind"])
        .arg(socket)
        .args(["/work/rex.sock", "--", "/work/rex", "--server=unix:///work/rex.sock", "--autostart=false"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = process.spawn()?;
    let mut bytes = Vec::new();
    const LIMIT: u64 = 2 * 1024 * 1024;
    timeout(Duration::from_secs(8), async {
        let mut stdout = child.stdout.take().ok_or("Missing helper stdout")?.take(LIMIT + 1);
        if stdout.read_to_end(&mut bytes).await? as u64 > LIMIT {
            return Err("Oversized helper reply".into());
        }
        if !child.wait().await?.success() {
            return Err(format!("Private CLI failed for {} {}", args[0], args[1]).into());
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    Ok(serde_json::from_slice(&bytes)?)
}

fn entries<'a>(report: &'a Value, key: &str) -> Result<&'a [Value]> {
    report.get(key).unwrap_or(report).as_array().map(Vec::as_slice).ok_or_else(|| format!("Missing {key} array").into())
}

#[tokio::test]
#[ignore = "needs the four verified private executables in OLO_REX_TEST_BUILDS"]
async fn pinned_helper_describes_the_api_and_the_connected_client() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    assert!(root.is_absolute() && root.canonicalize()? == root && !root.starts_with("/usr") && !root.starts_with("/opt"));
    for (version, maximum) in PINNED_BUILDS {
        let binary = root.join(version).join("rex");
        let server = Scratch::start_with(Some(binary.clone())).await?.ok_or("No private Rex server")?;
        let sock = &server.sock;
        let (client, _events) = server.connect_with_range(ApiRange::pinned(maximum)).await?;
        assert_eq!(client.server_version().await?.payload.version, version);
        client.session_bootstrap("all", None, Some(&[]), &[]).await?;
        client.client_set_label("Fixture").await?;
        let name = "fixture.summary";
        let action = KeymapAction { name: name.into(), kind: Some("client".into()), ..Default::default() };
        client.client_keymap(&[action], &[], &[]).await?;
        let id = client.client_id().ok_or("No fixture client ID")?;
        let inspected = client.call_raw("client.inspect", Some(json!({"client_id":id}))).await?.payload;
        let target = &inspected["client"];
        assert!(target["client_id"] == id && target["info"]["label"] == "Fixture");
        let methods = client.call_raw("help.all", None).await?.payload;
        const SPLIT: &str = "session.new_split";
        let split = entries(&methods, "methods")?.iter().find(|m| m["name"] == SPLIT).ok_or("Missing split contract")?;
        let list = cli(&binary, sock, &["api", "list", "--json"]).await?;
        assert!(entries(&list, "methods")?.iter().any(|m| m == SPLIT || m["name"] == SPLIT));
        let description = cli(&binary, sock, &["api", "describe", SPLIT, "--json"]).await?;
        let declared = &description["input_schema"]["properties"];
        assert!(declared.get("anchor_id").is_some() && declared.get("layout").is_some());
        assert!(declared == &split["input_schema"]["properties"]);
        let list = cli(&binary, sock, &["client", "ls", "--json"]).await?;
        let listed = entries(&list, "clients")?.iter().find(|c| c["client_id"] == id).ok_or("Private client missing from CLI")?;
        let detail = cli(&binary, sock, &["client", "inspect", id, "--json"]).await?;
        for row in [listed, &detail["client"]] {
            assert!(row["client_id"] == id && row["info"] == target["info"]);
            assert!(row["principal"] == target["principal"] && row["connected_at"] == target["connected_at"]);
        }
        assert!(detail["actions"] == inspected["actions"] && entries(&detail, "actions")?.iter().any(|a| a["name"] == name));
        assert!(client.session_list().await?.payload.is_empty());
        eprintln!("PASS {version} CLI matched the split schema and connected client at API {maximum}");
    }
    Ok(())
}
