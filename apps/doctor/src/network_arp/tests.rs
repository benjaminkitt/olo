// All operations use a private directory and synthetic driver identities.
// No test opens a kernel socket, invokes another program or changes a link.

use super::*;
use std::os::unix::fs::symlink;

const WIRE: &str = "02:00:00:00:01:01";
const RADIO: &str = "02:00:00:00:02:02";
const RANDOM: &str = "02:00:00:00:02:01";
const OTHER: &str = "02:00:00:00:01:05";
const WIFI: &str = "wlan0";
const ETH: &str = "enp3s0";

fn put(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn fake_permanent(path: &Path, _: &str) -> Check<[u8; 6]> {
    mac(text(&path.join("perm_address"))?.trim())
}

impl Site {
    fn net(&self, name: &str) -> PathBuf {
        self.root.join("sys/class/net").join(name)
    }

    fn conf(&self, name: &str) -> PathBuf {
        self.root.join("proc/sys/net/ipv4/conf").join(name)
    }

    fn values(&self, name: &str, values: [u8; 2]) {
        for (field, key) in KEYS.iter().enumerate() {
            put(&self.conf(name).join(key), format!("{}\n", values[field]));
        }
    }

    fn read(&self, name: &str) -> [u8; 2] {
        KEYS.map(|key| text(&self.conf(name).join(key)).unwrap().trim().parse().unwrap())
    }

    fn plug(&self, name: &str, index: u32, wifi: bool, permanent: &str, current: &str) {
        let net = self.net(name);
        fs::create_dir_all(net.join("device")).unwrap();
        if wifi {
            fs::create_dir_all(net.join("wireless")).unwrap();
        }
        put(&net.join("type"), "1\n");
        put(&net.join("ifindex"), format!("{index}\n"));
        put(&net.join("iflink"), format!("{index}\n"));
        put(&net.join("address"), current);
        put(&net.join("perm_address"), permanent);
        self.values(name, [0, 0]);
    }

    fn detach(&self, name: &str) {
        // Keep the old inodes alive to model the driver's removal while
        // the helper holds descriptors on the old controls.
        let node = self.net(name).metadata().unwrap().ino();
        fs::rename(self.net(name), self.root.join(format!("detached-{node}"))).unwrap();
        fs::rename(self.conf(name), self.root.join(format!("old-values-{node}"))).unwrap();
    }

    fn problem(&self) -> Problem {
        let endpoint = |adapter, name, ip: &str| {
            let net = self.net(name);
            let dev = self.device(name).unwrap();
            health::Endpoint {
                adapter,
                interface: name.to_owned(),
                ifindex: dev.index,
                path: format!("/fixture/{}", dev.index),
                current_mac: Some(text(&net.join("address")).unwrap()),
                permanent_mac: Some(text(&net.join("perm_address")).unwrap()),
                addresses: vec![format!("{ip}/24")],
                gateway: None,
                metric: None,
                arp_ignore: Some(self.effective(&dev, 0).unwrap()),
                arp_announce: Some(self.effective(&dev, 1).unwrap()),
            }
        };
        Problem {
            id: "network-000000000000000000000001".into(),
            incident: "example".into(),
            issue: Issue::SelfConflict,
            confidence: Confidence::Confirmed,
            current: true,
            local: Some(endpoint(Adapter::Ethernet, ETH, "192.0.2.21")),
            peer: Some(endpoint(Adapter::Wifi, WIFI, "192.0.2.22")),
            address: Some("192.0.2.21".parse().unwrap()),
            conflict_mac: Some(RANDOM.into()),
            times_ms: vec![1000],
            dhcp: true,
            action: Some(Action::LimitArp),
        }
    }

    fn fix(&self) -> Undo {
        self.repair(&self.problem(), &|| false).unwrap()
    }

    fn no_hooks(&self) {
        for sub in [RULES, PROGRAMS, "run"] {
            let dir = self.root.join(sub);
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries {
                    assert!(entry.unwrap().file_type().unwrap().is_dir(), "left a file in {sub}");
                }
            }
        }
    }
}

fn setup() -> (tempfile::TempDir, Site) {
    let dir = crate::test_dir::new("doctor-network-");
    let site = Site { root: dir.path().into(), image: dir.path().join("doctor"), owner: dir.path().metadata().unwrap().uid(), permanent: fake_permanent };
    for sub in [RULES, PROGRAMS, "run"] {
        fs::create_dir_all(site.root.join(sub)).unwrap();
    }
    put(&site.image, b"synthetic executable");
    site.plug(ETH, 3, false, WIRE, WIRE);
    site.plug(WIFI, 4, true, RADIO, RANDOM);
    site.plug("enp6s0", 8, false, OTHER, OTHER);
    site.values("all", [0, 0]);
    site.values("default", [0, 0]);
    (dir, site)
}

#[test]
fn only_the_confirmed_pair_and_unchanged_settings_are_undone() {
    let (_dir, site) = setup();
    site.values("all", [1, 0]);
    site.values(WIFI, [2, 0]);
    let receipt = site.fix();
    assert_eq!(site.read(ETH), [0, 2]);
    assert_eq!(site.read(WIFI), [2, 2]);
    assert_eq!(site.read("all"), [1, 0]);
    assert_eq!(site.read("default"), [0, 0]);
    assert_eq!(site.read("enp6s0"), [0, 0]);
    let saved = serde_json::to_vec(&receipt).unwrap();
    let undo: Undo = serde_json::from_slice(&saved).unwrap();
    site.values(ETH, [0, 1]);
    site.reverse(&undo, &|| false).unwrap();
    assert_eq!(site.read(ETH), [0, 1]);
    assert_eq!(site.read(WIFI), [2, 0]);
    site.no_hooks();
    assert!(site.reverse(&undo, &|| false).is_err());
}

#[test]
fn undo_keeps_the_repair_until_the_same_adapter_can_be_identified() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    let address = site.net(WIFI).join("perm_address");
    fs::remove_file(&address).unwrap();
    assert_eq!(site.reverse(&receipt, &|| false), Err(CHANGED));
    assert_eq!(site.read(ETH), TARGET);
    assert_eq!(site.read(WIFI), TARGET);

    // The driver starts answering again after a change of Wi-Fi address.
    put(&address, RADIO);
    put(&site.net(WIFI).join("address"), "02:00:00:00:02:99");
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(ETH), [0, 0]);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}

#[test]
fn undo_can_restore_the_peer_with_an_unidentified_new_dock_at_the_old_name() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    site.detach(ETH);
    site.detach("enp6s0");
    site.plug(ETH, 3, false, OTHER, WIRE);
    fs::remove_file(site.net(ETH).join("perm_address")).unwrap();
    site.values(ETH, TARGET);
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(ETH), TARGET);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}

#[test]
fn a_new_dock_cannot_inherit_the_old_one_by_name_or_index() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    site.detach(ETH);
    site.detach("enp6s0");
    site.plug(ETH, 3, false, OTHER, WIRE);
    site.added(&receipt, 3).unwrap();
    assert_eq!(site.read(ETH), [0, 0]);
    site.values(ETH, TARGET);
    site.detach(WIFI);
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(ETH), TARGET, "Undo changed an unrelated dock");
    site.no_hooks();
}

#[test]
fn a_replacement_dock_can_be_repaired_and_undone_separately() {
    for (manual, old_first) in [(true, true), (false, true), (false, false)] {
        let (_dir, site) = setup();
        if manual {
            site.values(WIFI, TARGET);
        }
        // Each dock answered an address check for the same Wi-Fi profile.
        let conflict = || {
            let mut p = site.problem();
            std::mem::swap(&mut p.local, &mut p.peer);
            p.address = Some("192.0.2.22".parse().unwrap());
            p.conflict_mac = p.peer.as_ref().unwrap().current_mac.clone();
            p
        };
        let first = site.repair(&conflict(), &|| false).unwrap();
        site.detach(ETH);
        site.detach("enp6s0");
        site.plug(ETH, 3, false, OTHER, OTHER);
        site.added(&first, 3).unwrap();
        assert_eq!(site.read(ETH), [0, 0]);

        // A new repair cannot take over a setting somebody changed
        // on the same instance. Replug Wi-Fi to apply its original rule.
        if !manual {
            site.values(WIFI, [0, 2]);
            assert_eq!(site.repair(&conflict(), &|| false), Err(MANUAL));
            assert_eq!(site.read(WIFI), [0, 2]);
            assert_eq!(site.read(ETH), [0, 0]);
            site.detach(WIFI);
            site.plug(WIFI, 14, true, RADIO, RANDOM);
            site.added(&first, 14).unwrap();
        }

        let second = site.repair(&conflict(), &|| false).unwrap();
        assert_eq!(site.read(ETH), TARGET);
        site.plug("dock7", 17, false, WIRE, WIRE);
        site.added(&second, 17).unwrap();
        assert_eq!(site.read("dock7"), [0, 0]);
        site.added(&first, 17).unwrap();
        assert_eq!(site.read("dock7"), TARGET);

        let (undo, next, restored, still_fixed) = if old_first { (&first, &second, "dock7", ETH) } else { (&second, &first, ETH, "dock7") };
        site.reverse(undo, &|| false).unwrap();
        assert_eq!(site.read(restored), [0, 0]);
        assert_eq!(site.read(still_fixed), TARGET);
        assert_eq!(site.read(WIFI), if old_first && !manual { [0, 0] } else { TARGET });

        // Undo of the first repair can leave Wi-Fi answering for the
        // second dock. A fresh conflict in that direction needs only Wi-Fi.
        if old_first && !manual {
            let wifi = site.fix();
            assert_eq!(site.read(WIFI), TARGET);
            site.values(WIFI, [2, 2]);
            site.reverse(next, &|| false).unwrap();
            assert_eq!(site.read(WIFI), [2, 2]);
            site.reverse(&wifi, &|| false).unwrap();
            assert_eq!(site.read(WIFI), [2, 0]);
        } else {
            site.reverse(next, &|| false).unwrap();
            assert_eq!(site.read(WIFI), if manual { TARGET } else { [0, 0] });
        }
        assert_eq!(site.read(still_fixed), [0, 0]);
        site.no_hooks();
    }
}

#[test]
fn on_boot_and_replug_rules_follow_hardware_and_keep_later_edits() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    // A reboot clears the runtime ownership records. The next network
    // activation can have a new name, new index and randomized address.
    fs::remove_dir_all(site.root.join("run")).unwrap();
    fs::create_dir(site.root.join("run")).unwrap();
    site.detach(ETH);
    site.detach(WIFI);
    site.plug("wired7", 27, false, WIRE, WIRE);
    site.plug("wifi8", 28, true, RADIO, "02:00:00:00:02:99");
    site.added(&receipt, 27).unwrap();
    site.added(&receipt, 28).unwrap();
    assert_eq!(site.read("wired7"), TARGET);
    assert_eq!(site.read("wifi8"), TARGET);
    site.values("wifi8", [0, 1]);
    site.added(&receipt, 28).unwrap();
    assert_eq!(site.read("wifi8"), [0, 1]);
    site.detach("wired7");
    site.plug("eth9", 39, false, WIRE, WIRE);
    site.values("eth9", [2, 0]);
    site.added(&receipt, 39).unwrap();
    assert_eq!(site.read("eth9"), [2, 2]);
    put(&site.root.join("etc/sysctl.d/manual.conf"), "net.ipv4.conf.eth9.arp_announce = 2\n");
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read("eth9"), [2, 2]);
    assert_eq!(site.read("wifi8"), [0, 1]);
    site.no_hooks();
}

#[test]
fn manual_and_equivalent_settings_are_left_in_place() {
    let (_dir, site) = setup();
    let policy = site.root.join("etc/sysctl.d/manual.conf");
    for content in ["net.ipv4.conf.wlan0.arp_ignore = 0\n", "-net/ipv4/conf/enp*/arp_announce=0\n", "net.ipv4.conf.wlan0.* = 0\n"] {
        put(&policy, content);
        assert_eq!(site.repair(&site.problem(), &|| false), Err(MANUAL));
        assert_eq!(fs::read_to_string(&policy).unwrap(), content);
        assert_eq!(site.read(ETH), [0, 0]);
        assert_eq!(site.read(WIFI), [0, 0]);
        site.no_hooks();
    }
    fs::remove_file(&policy).unwrap();
    site.values(WIFI, [0, 1]);
    assert_eq!(site.repair(&site.problem(), &|| false), Err(MANUAL));
    site.values("all", [2, 2]);
    assert!(site.repair(&site.problem(), &|| false).is_err());
    assert_eq!(site.read("all"), [2, 2]);
    assert_eq!(site.read(WIFI), [0, 1]);
    site.no_hooks();
}

#[test]
fn a_stale_confirmation_or_a_link_now_in_a_bridge_cannot_enable_a_rule() {
    let (_dir, site) = setup();
    let mut weak = site.problem();
    weak.confidence = Confidence::Uncertain;
    assert_eq!(site.repair(&weak, &|| false), Err(CHANGED));
    let old = site.problem();
    site.values("all", [1, 0]);
    assert_eq!(site.repair(&old, &|| false), Err(CHANGED));
    site.values("all", [0, 0]);
    put(&site.net(WIFI).join("address"), "02:00:00:00:02:08");
    assert_eq!(site.repair(&old, &|| false), Err(CHANGED));
    put(&site.net(WIFI).join("address"), RANDOM);
    put(&site.net(ETH).join("upper_br0"), "bridge");
    assert_eq!(site.repair(&old, &|| false), Err(CHANGED));
    assert_eq!(site.read(ETH), [0, 0]);
    site.no_hooks();
}

#[test]
fn cancellation_or_replacement_midway_rolls_back_only_our_own_changes() {
    for replace in [false, true] {
        let (_dir, site) = setup();
        let old = site.problem();
        let result = site.repair(&old, &|| {
            if site.read(ETH) != [1, 0] {
                return false;
            }
            if replace {
                site.detach(WIFI);
                site.plug(WIFI, 4, true, OTHER, RANDOM);
            }
            !replace
        });
        assert_eq!(result, Err(if replace { CHANGED } else { CANCELED }));
        assert_eq!(site.read(ETH), [0, 0]);
        assert_eq!(site.read(WIFI), [0, 0]);
        site.no_hooks();
    }
}

#[test]
fn a_failed_undo_restores_the_working_rule_and_a_later_edit_blocks_removal() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    assert_eq!(site.reverse(&receipt, &|| site.read(ETH)[0] == 0), Err(CANCELED));
    assert_eq!(site.read(ETH), TARGET);
    assert_eq!(site.read(WIFI), TARGET);
    assert!(site.installed(&receipt, true).is_ok());
    let rule = site.policy(&receipt).unwrap();
    let original = fs::read(&rule).unwrap();
    let changed = [original.as_slice(), b"# Administrator edit\n"].concat();
    fs::write(&rule, &changed).unwrap();
    assert!(site.reverse(&receipt, &|| false).is_err());
    assert_eq!(fs::read(&rule).unwrap(), changed);
    assert_eq!(site.read(ETH), TARGET);
    fs::write(&rule, original).unwrap();
    let image = site.program(&receipt).unwrap();
    fs::write(&image, b"administrator's replacement").unwrap();
    assert!(site.installed(&receipt, false).is_err());
    assert!(site.reverse(&receipt, &|| false).is_err());
    assert_eq!(fs::read(image).unwrap(), b"administrator's replacement");
    assert_eq!(site.read(ETH), TARGET);
}

#[test]
fn a_confirmed_pair_of_ethernet_ports_leaves_wireless_alone() {
    let (_dir, site) = setup();
    let mut problem = site.problem();
    let peer = problem.peer.as_mut().unwrap();
    peer.adapter = Adapter::Ethernet;
    peer.interface = "enp6s0".into();
    peer.ifindex = 8;
    peer.path = "/fixture/8".into();
    peer.current_mac = Some(OTHER.into());
    peer.permanent_mac = Some(OTHER.into());
    problem.conflict_mac = Some(OTHER.into());
    let receipt = site.repair(&problem, &|| false).unwrap();
    assert_eq!(site.read(ETH), TARGET);
    assert_eq!(site.read("enp6s0"), TARGET);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.detach("enp6s0");
    site.plug("dock5", 19, false, OTHER, OTHER);
    site.added(&receipt, 19).unwrap();
    assert_eq!(site.read("dock5"), TARGET);
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(ETH), [0, 0]);
    assert_eq!(site.read("dock5"), [0, 0]);
    assert_eq!(site.read(WIFI), [0, 0]);
}

#[test]
fn a_later_doctor_can_undo_the_installed_hook_but_an_old_receipt_cannot_undo_its_successor() {
    let (_dir, site) = setup();
    let first = site.fix();
    let history = serde_json::to_vec(&first).unwrap();
    let program = site.program(&first).unwrap();
    let installed = fs::read(&program).unwrap();

    // Upgrading the desktop replaces the user's executable. The installed
    // program stays root-owned until the user undoes that particular fix.
    put(&site.image, b"a different Doctor several releases later");
    let receipt: Undo = serde_json::from_slice(&history).unwrap();
    assert!(site.installed(&receipt, true).is_ok());
    assert_eq!(site.repair(&site.problem(), &|| false), Err(MANUAL));
    assert_eq!(fs::read(&program).unwrap(), installed);
    site.reverse(&receipt, &|| false).unwrap();
    assert!(!program.exists());
    site.no_hooks();

    let next = site.fix();
    assert_ne!(receipt, next);
    assert!(site.reverse(&receipt, &|| false).is_err());
    assert!(site.installed(&next, true).is_ok());
    assert_eq!(site.read(WIFI), TARGET);
    assert_eq!(site.read(ETH), TARGET);
    site.reverse(&next, &|| false).unwrap();
    assert_eq!(site.read(WIFI), [0, 0]);
    assert_eq!(site.read(ETH), [0, 0]);
    site.no_hooks();
}

#[test]
fn the_repair_does_not_need_access_to_networkmanager_dispatcher_scripts() {
    let (_dir, site) = setup();
    let other = site.root.join("administrators-files");
    put(&other.join("keep"), b"existing setting");
    let link = site.root.join("etc/NetworkManager/dispatcher.d");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&other, &link).unwrap();
    let repair = site.fix();
    assert_eq!(site.read(ETH), TARGET);
    assert_eq!(fs::read_link(&link).unwrap(), other);
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
    assert_eq!(fs::read(other.join("keep")).unwrap(), b"existing setting");
    site.reverse(&repair, &|| false).unwrap();
    site.no_hooks();
}

#[test]
fn undo_obeys_the_active_sysctl_file_when_an_administrator_replaces_a_vendor_file() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    let stock = site.root.join("usr/lib/sysctl.d/70-site.conf");
    let replacement = site.root.join("etc/sysctl.d/70-site.conf");
    put(&stock, "net.ipv4.conf.*.arp_ignore = 0\n");
    let manual = "net.ipv4.conf.wlan0.arp_ignore = 1\n";
    put(&replacement, manual);

    // Only the Wi-Fi setting belongs to the replacement file. The
    // same-named vendor file does not apply to the wired port.
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(WIFI), [1, 0]);
    assert_eq!(site.read(ETH), [0, 0]);
    assert_eq!(fs::read_to_string(replacement).unwrap(), manual);
    site.no_hooks();
}

#[test]
fn a_new_administrator_setting_survives_cancellation_during_repair() {
    let (_dir, site) = setup();
    let policy = site.root.join("etc/sysctl.d/70-site.conf");
    let manual = "net.ipv4.conf.enp3s0.arp_ignore = 1\n";
    let result = site.repair(&site.problem(), &|| {
        if site.read(ETH) == [1, 0] {
            put(&policy, manual);
            site.values(ETH, [1, 0]);
            return true;
        }
        false
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(policy).unwrap(), manual);
    assert_eq!(site.read(ETH), [1, 0]);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}

#[test]
fn an_administrator_mask_hides_only_its_own_vendor_file() {
    let (_dir, site) = setup();
    let stock = site.root.join("usr/lib/sysctl.d/70-site.conf");
    put(&stock, "net.ipv4.conf.wlan0.arp_announce = 0\n");
    let mask = site.root.join("etc/sysctl.d/70-site.conf");
    fs::create_dir_all(mask.parent().unwrap()).unwrap();
    symlink("/dev/null", &mask).unwrap();

    // An independent administrator file still applies beside the mask.
    let extra = site.root.join("run/sysctl.d/90-other.conf");
    put(&extra, "net/ipv4/conf/enp*/arp_ignore = 0\n");
    assert_eq!(site.repair(&site.problem(), &|| false), Err(MANUAL));
    site.no_hooks();
    fs::remove_file(extra).unwrap();
    let receipt = site.fix();
    assert_eq!(site.read(WIFI), TARGET);

    // Once the mask goes away, the vendor's setting applies when the device returns.
    fs::remove_file(mask).unwrap();
    site.detach(WIFI);
    site.plug(WIFI, 7, true, RADIO, RANDOM);
    site.added(&receipt, 7).unwrap();
    assert_eq!(site.read(WIFI), [1, 0]);
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}

#[test]
fn an_administrator_change_during_undo_survives_cancellation_and_retry() {
    let (_dir, site) = setup();
    let receipt = site.fix();
    let policy = site.root.join("etc/sysctl.d/70-site.conf");
    let manual = "net.ipv4.conf.enp3s0.arp_ignore = 0\n";
    let result = site.reverse(&receipt, &|| {
        if site.read(ETH) == [0, 0] {
            put(&policy, manual);
            return true;
        }
        false
    });
    assert_eq!(result, Err(CANCELED));
    assert_eq!(site.read(ETH), [0, 2]);
    assert_eq!(site.read(WIFI), TARGET);
    site.reverse(&receipt, &|| false).unwrap();
    assert_eq!(fs::read_to_string(policy).unwrap(), manual);
    assert_eq!(site.read(ETH), [0, 0]);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}

#[test]
fn a_new_administrator_zero_stays_in_force_during_the_whole_repair() {
    let (_dir, site) = setup();
    let policy = site.root.join("etc/sysctl.d/70-site.conf");
    let manual = "net.ipv4.conf.wlan0.arp_ignore = 0\n";
    let changed = std::cell::Cell::new(false);
    let result = site.repair(&site.problem(), &|| {
        if policy.exists() {
            changed.set(changed.get() || site.read(WIFI)[0] != 0);
        } else if site.read(ETH) == TARGET {
            put(&policy, manual);
        }
        false
    });
    assert_eq!(result, Err(MANUAL));
    assert_eq!(fs::read_to_string(policy).unwrap(), manual);
    assert!(!changed.get(), "Doctor briefly overrode a manual zero");
    assert_eq!(site.read(ETH), [0, 0]);
    assert_eq!(site.read(WIFI), [0, 0]);
    site.no_hooks();
}
