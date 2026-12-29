//! The OTalk updater's PackageKit calls on the signed Ubuntu guest.
//! Run through tools/dev/rex-packages/check. The guest has no network
//! interface except loopback and no access to the host system bus.

#[path = "../src/server/local/candidate.rs"]
mod candidate;

use olo_rex_client::manage::upgrade::{Channel, Installation};
use olo_system::packages;
use std::{fs, path::Path};

fn require_guest() {
    assert_eq!(std::env::var("OLO_REX_PACKAGE_GUEST").as_deref(), Ok("3927-to-3930"));
    assert_eq!(fs::read_to_string("/sys/class/dmi/id/product_name").unwrap().trim(), "Olo-Rex-Test");
    assert_eq!(fs::read_to_string("/mnt/olo/olo-package-test").unwrap(), "olo-rex-disposable-guest-v1\n");
    assert_eq!(fs::read_to_string("/run/olo-rex-update").unwrap(), "packagekit\n");
    let interfaces: Vec<_> = fs::read_dir("/sys/class/net").unwrap().map(|device| device.unwrap().file_name()).collect();
    assert_eq!(interfaces, ["lo"]);
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(mounts.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.get(4) == Some(&"/mnt/olo") && fields[5].split(',').any(|v| v == "ro") && line.contains(" - iso9660 /dev/sr")
    }));
    assert!(Path::new("/run/cloud-init/instance-data.json").is_file());
    assert!(std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none());
}

fn installed(expected: &str) {
    let found = packages::resolve(&["rex"]).unwrap();
    for package in &found {
        println!("PackageKit returned {} installed={}", package.id, package.installed);
    }
    let [current] = &found[..] else { panic!("Expected one installed Rex package") };
    assert!(current.installed);
    assert_eq!(current.name(), "rex");
    assert_eq!(current.version(), expected);
    println!("Installed {}", current.id);
}

#[test]
#[ignore = "Requires the disposable offline Ubuntu image and signed fixture disk"]
fn upgrade_through_packagekit() {
    require_guest();
    installed("1.1.0~alpha.3927");
    let updates = packages::updates().unwrap();
    let mut rex = updates.iter().filter(|p| p.name() == "rex");
    let update = rex.next().expect("Missing signed Rex candidate");
    assert!(rex.next().is_none());
    println!("Candidate {}", update.id);
    let fields: Vec<_> = update.id.split(';').collect();
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[..3], ["rex", "1.1.0~alpha.3930", "amd64"]);
    assert_eq!(fields[3], "superlogical-snapshot-main");
    let target = candidate::target(Installation::Apt, Channel::Snapshot, "amd64", "1.1.0-snapshot.3927", update);
    assert_eq!(target.as_deref(), Some("1.1.0-snapshot.3930"));
    packages::update(vec![update.id.clone()], &mut |event| println!("PackageKit {event:?}")).unwrap();
    installed("1.1.0~alpha.3930");
    println!("OLO_REX_PACKAGEKIT_PASS");
}
