//! `olo-net-admin`'s `conf` request against `nm-fake`, end to end, on a
//! private `olo-bus` instance: the services' order is saved,
//! NetworkManager reads it again, and the links NetworkManager set up
//! take it. A link another program set up is left alone.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::Write,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_system::netconf::{Dns, NetConf, Service};

/// Ends only a broken test: each step takes well under a second.
const HANG_GUARD: Duration = Duration::from_secs(30);

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn state(bus: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_nm-fake")).args(["--address", bus, "--tell", "state"]).output().expect("nm-fake --tell");
    assert!(out.status.success(), "nm-fake --tell state: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).expect("its state")
}

fn link<'a>(state: &'a serde_json::Value, interface: &str) -> &'a serde_json::Value {
    state["devices"].as_array().and_then(|d| d.iter().find(|d| d["interface"] == interface)).unwrap_or_else(|| panic!("no {interface} in {state}"))
}

/// Saving the Network settings gave every link connected a `Reapply`,
/// Tailscale's tunnel too. NetworkManager then set the tunnel's address
/// again, and the kernel dropped Tailscale's IPv4 routes with it
/// (2026-12-22).
#[ignore = "live: NetworkManager's stand-in on a private bus"]
#[test]
fn saving_the_order_leaves_a_link_another_program_set_up_alone() {
    let folder = test_dir::with_limit("net-admin-", 103);
    let dir = folder.path();
    let bus = format!("unix:path={}/bus", dir.display());
    let root = dir.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::thread::scope(|scope| {
        let (stop, stopped) = async_channel::bounded::<()>(1);
        let (listening, ready) = mpsc::channel();
        let socket = &bus;
        scope.spawn(move || {
            async_io::block_on(async {
                let mut daemon = olo_bus::bus::Bus::for_address(Some(socket)).await.unwrap();
                listening.send(()).unwrap();
                futures_lite::future::or(daemon.run(), async {
                    let _ = stopped.recv().await;
                    Ok(())
                })
                .await
                .unwrap();
                daemon.cleanup().await.unwrap();
            });
        });
        ready.recv_timeout(HANG_GUARD).expect("hang guard: private bus never listened");
        let fake = Command::new(env!("CARGO_BIN_EXE_nm-fake"))
            .args(["--address", &bus, "--wifi", "Home", "--external", "tailscale0"])
            .env("OLO_NET_ROOT", &root)
            .stderr(Stdio::null())
            .spawn()
            .expect("nm-fake");
        let _fake = Killed(fake);
        let start = Instant::now();
        while !Command::new(env!("CARGO_BIN_EXE_nm-fake")).args(["--address", &bus, "--tell", "state"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
            assert!(start.elapsed() < HANG_GUARD, "hang guard: nm-fake never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(link(&state(&bus), "wlan0")["metric"], 600, "Wi-Fi after Ethernet at first");

        // Wi-Fi first, as Preferences sends it.
        let request = serde_json::json!({ "conf": NetConf { order: vec![Service::Wifi, Service::Ethernet], dns: Dns::default() } });
        let mut admin = Command::new(env!("CARGO_BIN_EXE_olo-net-admin"))
            .arg("serve")
            .env("OLO_NM_BUS", &bus)
            .env("OLO_NET_ROOT", &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("olo-net-admin");
        let mut input = admin.stdin.take().unwrap();
        writeln!(input, "{request}").unwrap();
        drop(input);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || _ = tx.send(admin.wait_with_output()));
        let out = rx.recv_timeout(HANG_GUARD).expect("hang guard: olo-net-admin never answered").expect("olo-net-admin's answer");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), r#"{"ok":true}"#);

        let now = state(&bus);
        let (wifi, tunnel) = (link(&now, "wlan0"), link(&now, "tailscale0"));
        assert_eq!(wifi["metric"], 100, "the Wi-Fi link takes the new order: {now}");
        assert_eq!(tunnel["reapplied"], 0, "the tunnel another program set up is left alone: {now}");
        drop(stop);
    });
}
