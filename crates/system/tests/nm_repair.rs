//! Exercise the public repair calls and route notifications on a private
//! Olo bus. The test process that can call Reapply inherits no host buses.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

use olo_system::network::{
    self, Kind,
    repair::{Candidate, Outcome, attempt, candidates},
    repair_worker,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Fake(Child);

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Network(zbus::blocking::Connection);

impl Network {
    fn tell(&self, command: &str) -> Value {
        let reply = self.0.call_method(Some("org.freedesktop.NetworkManager"), "/org/olo/NmFake", Some("org.olo.NmFake"), "Tell", &(command,)).unwrap();
        serde_json::from_str(&reply.body().deserialize::<String>().unwrap()).unwrap()
    }

    fn no_requests(&self) {
        let state = self.tell("state");
        assert!(state["devices"].as_array().unwrap().iter().all(|d| d["attempts"] == 0), "{state}");
    }
}

fn candidate() -> Candidate {
    let found = candidates().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    found.into_iter().next().unwrap()
}

fn private(test: impl Fn(), run: impl FnOnce(Network)) {
    let (_, name) = std::any::type_name_of_val(&test).split_once("::").unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_REPAIR", test: name, args: &["--ignored", "--exact", name, "--nocapture"] };
    if invocation.is_child() {
        let home = std::env::var("HOME").unwrap();
        let address = format!("unix:path={home}/bus");
        for key in ["OLO_NM_BUS", "DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
            assert_eq!(std::env::var(key).unwrap(), address);
        }
        network::until_up().expect("private NetworkManager");
        let conn = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(Duration::from_secs(10)).build().unwrap();
        run(Network(conn));
        std::fs::write(Path::new(&home).join("finished"), []).unwrap();
        return;
    }
    // The parent owns the service so a hung client cannot leave it running.
    let folder = test_dir::create(Path::new("/var/tmp"), "nm-repair-", 6);
    let dir = folder.path();
    let address = format!("unix:path={}/bus", dir.display());
    let isolate = |mut cmd: Command| {
        cmd.env_clear().env("HOME", dir).env("TMPDIR", dir).env("XDG_RUNTIME_DIR", dir).env("OLO_NET_ROOT", dir).current_dir(dir);
        for key in ["OLO_NM_BUS", "DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
            cmd.env(key, &address);
        }
        cmd
    };
    let mut bus = async_io::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    std::thread::scope(|scope| {
        let (stop, stopped) = async_channel::bounded::<()>(1);
        scope.spawn(move || {
            async_io::block_on(async {
                futures_lite::future::or(bus.run(), async {
                    let _ = stopped.recv().await;
                    Ok(())
                })
                .await
                .unwrap();
                bus.cleanup().await.unwrap();
            });
        });
        let mut fake = isolate(Command::new(env!("CARGO_BIN_EXE_nm-fake")));
        fake.args(["--address", &address, "--wired", "--wired", "--wifi", "Home", "--external", "tailscale0", "--dump", "profiles.json"]);
        let _fake = Fake(fake.spawn().expect("start nm-fake"));
        let mut child = invocation.prepare(&mut isolate(Command::new(std::env::current_exe().unwrap()))).spawn().unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(60)).success(), "failed in {name}");
        assert!(dir.join("finished").is_file(), "{name} did not run");
        drop(stop);
    });
}

#[ignore = "live: nm-fake on a private Olo bus"]
#[test]
fn repair_keeps_the_applied_profile_and_waits_for_the_route_to_return() {
    private(repair_keeps_the_applied_profile_and_waits_for_the_route_to_return, |nm| {
        let profiles = std::fs::read("profiles.json").unwrap();
        nm.tell("wired missing");
        let target = candidate();
        nm.tell("enp4s0 retire-ip4");
        assert!(attempt(&target, true).is_err(), "a missing peer needs a fresh address check");
        nm.no_requests();
        nm.tell("enp4s0 restore-ip4");
        assert_eq!(candidate(), target);
        nm.tell("wired restored");
        nm.tell("enp4s0 local");
        nm.tell("wired revise"); // An applied metric that differs from the saved profile.
        assert!(candidates().unwrap().is_empty());
        for (loss, returns) in [("wired missing-only", true), ("wired stuck-only", false)] {
            let (tx, rx) = mpsc::channel();
            let _watch = repair_worker::watch(move || {
                let _ = tx.send(());
            })
            .unwrap();
            let wake = |event| rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("no notification for {event}"));
            wake("subscription");
            let missing = nm.tell(loss);
            wake(loss);
            assert_eq!(network::links().unwrap().primary, Some(Kind::Wifi));
            let target = candidate();
            assert_eq!(target.interface, "enp3s0");
            assert_eq!(target.router().to_string(), "192.168.1.1");
            assert_eq!(attempt(&target, true).unwrap(), Outcome::Submitted);
            let now = nm.tell("state");
            let wired = &now["devices"][0];
            let version = &missing["devices"][0]["version"];
            assert!(version.as_u64().unwrap() > 1);
            assert_eq!(wired["last_reapply"], json!({"version":version,"flags":1,"unchanged":true}));
            assert_eq!(wired["metric"], 105);
            assert!(now["devices"].as_array().unwrap()[1..].iter().all(|d| d["attempts"] == 0));
            assert_eq!(candidates().unwrap().is_empty(), returns);
            if !returns {
                assert_eq!(now["primary"], "wlan0");
                nm.tell("wired restored");
            }
            wake("route recovery");
            let links = network::links().unwrap();
            assert_eq!(links.primary, Some(Kind::Ethernet));
            assert_eq!(links.wired.unwrap().gateway.as_deref(), Some("192.168.1.1"));
            assert_eq!(std::fs::read("profiles.json").unwrap(), profiles);
        }
    });
}

#[ignore = "live: nm-fake on a private Olo bus"]
#[test]
fn automatic_repairs_cannot_prompt_and_driver_errors_leave_the_route_missing() {
    private(automatic_repairs_cannot_prompt_and_driver_errors_leave_the_route_missing, |nm| {
        nm.tell("wired stale");
        let target = candidate();
        let (tx, rx) = mpsc::channel();
        let watch = repair_worker::watch(move || {
            let _ = tx.send(());
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("permission subscription");
        // Signing in can change only the device's connectivity result.
        // Don't restart its link or require another lease to resume repair.
        nm.tell("portal");
        rx.recv_timeout(Duration::from_secs(10)).expect("sign-in required");
        assert!(candidates().unwrap().is_empty());
        for automatic in [false, true] {
            assert_eq!(attempt(&target, automatic).unwrap(), Outcome::Obsolete);
        }
        nm.no_requests();
        nm.tell("portal off");
        rx.recv_timeout(Duration::from_secs(10)).expect("sign-in completed");
        assert_eq!(candidate(), target);
        for permission in ["permission absent", "permission no", "permission auth"] {
            nm.tell(permission);
            rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("no notification for {permission}"));
            assert_eq!(candidate(), target, "the activation changed with {permission}");
            assert_eq!(attempt(&target, true).unwrap(), Outcome::Blocked, "{permission}");
            if permission != "permission auth" {
                assert_eq!(attempt(&target, false).unwrap(), Outcome::Blocked, "{permission}");
            }
        }
        nm.no_requests();
        nm.tell("permission yes");
        rx.recv_timeout(Duration::from_secs(10)).expect("network control granted");
        drop(watch);
        assert_eq!(attempt(&target, true).unwrap(), Outcome::Submitted);
        assert!(candidates().unwrap().is_empty());

        nm.tell("wired stale");
        nm.tell("permission auth");
        assert_eq!(attempt(&candidate(), false).unwrap(), Outcome::Submitted);
        assert!(candidates().unwrap().is_empty());

        nm.tell("permission yes");
        nm.tell("wired missing");
        nm.tell("wired refuse-reapply");
        assert!(attempt(&candidate(), true).is_err());
        assert_eq!(candidate().interface, "enp3s0");
        let state = nm.tell("state");
        assert_eq!(state["devices"][0]["attempts"], 3);
        assert_eq!(state["devices"][0]["reapplied"], 2);
    });
}

#[ignore = "live: nm-fake on a private Olo bus"]
#[test]
fn stale_or_ineligible_links_never_receive_reapply() {
    private(stale_or_ineligible_links_never_receive_reapply, |nm| {
        for change in [
            "wired external",
            "wired vpn",
            "wired manual",
            "wired never-default",
            "wired local",
            "wired subnet",
            "wired ipv6",
            "wired conflict",
            "wired down",
            "wired restored",
            "wired renew",
            "wired revise",
            "wired replace",
            "enp4s0 address 192.168.1.20",
            "wired remove",
        ] {
            nm.tell("wired up");
            nm.tell("wired missing");
            let original = candidate();
            nm.tell(change);
            if change == "wired ipv6" {
                let status = network::status().unwrap();
                assert_eq!(status.primary, Some(Kind::Ethernet));
                assert_eq!(status.primary_device.as_deref(), Some(original.device.as_str()));
                assert!(status.primary_ipv6, "Ethernet lost its IPv4 route but still has an IPv6 gateway");
            }
            assert_eq!(attempt(&original, false).unwrap(), Outcome::Obsolete, "{change}");
            if matches!(change, "wired renew" | "wired revise" | "wired replace") {
                assert_ne!(candidate(), original, "{change}");
            } else {
                assert!(candidates().unwrap().is_empty(), "{change}");
            }
            nm.no_requests();
            if change.starts_with("enp4s0") {
                nm.tell("enp4s0 address 192.168.2.20");
            }
        }
    });
}
