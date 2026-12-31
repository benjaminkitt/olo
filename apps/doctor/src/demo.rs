//! `OLO_DOCTOR_DEMO=1`: a made-up report, one of every kind of finding
//! (a critical one, problems with a fix and without, what's recommended,
//! suggestions), what's fine, an undo and something ignored, so the
//! window can be looked at and tried headless without looking at the
//! computer it runs on, nor telling its Deskbar. Its fixes change
//! nothing: each takes a moment and is then gone from the next look
//! (Intel's video driver's fails, to show a failure; the worktrunk
//! suggestion and its undo turn into each other). Ignoring is real (the
//! session's config folder's list): with no list yet, GNOME's services
//! are ignored, to show the section.

use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use crate::checks::{Finding, Fine, Fix, Report, Severity, Undo};

pub fn on() -> bool {
    std::env::var_os("OLO_DOCTOR_DEMO").is_some_and(|v| !v.is_empty() && v != "0")
}

/// What its fixes have fixed ("undone:worktrunk": its undo pressed).
static FIXED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

const WORKTRUNK: &str = "worktrunk-place";
const UNDONE_WORKTRUNK: &str = "undone:worktrunk";

fn finding(id: &str, severity: Severity, title: &str, detail: &str, fix: Option<(&str, bool)>) -> Finding {
    Finding { id: id.into(), severity, title: title.into(), detail: detail.into(), fix: fix.map(|(label, root)| Fix { label: label.into(), root, steps: Vec::new() }) }
}

// The demo's actions only change FIXED. No NetworkManager, helper or
// machine-wide settings take part, including when Doctor checks again.
const CONFLICT: &str = "network-000000000000000000000001";
const ROUTE: &str = "network-000000000000000000000002";
const SERVICE: &str = "network-000000000000000000000003";
const STOP: &str = "applied:network-000000000000000000000003";
const DNS: &str = "network-000000000000000000000004";

fn network(example: &str) -> Report {
    use olo_system::network::health::{Action, Adapter, Confidence, Endpoint, Health, Issue, Problem, Started};
    let fixed = FIXED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut report = Report::default();
    let mut health = Health { available: true, ..Health::default() };
    let mut problem = Problem {
        id: SERVICE.into(),
        incident: SERVICE.into(),
        issue: Issue::ManagerUnavailable,
        confidence: Confidence::Confirmed,
        current: true,
        local: None,
        peer: None,
        address: None,
        conflict_mac: None,
        times_ms: vec![],
        dhcp: false,
        action: Some(Action::StartManager),
    };
    if matches!(example, "network-manager" | "network-started") {
        if fixed.contains(SERVICE) || (example == "network-started" && !fixed.contains(STOP)) {
            let saved = Started { boot: "demo".into(), invocation: "example".into() };
            let undo = crate::network::Repair::StopManager(saved);
            let steps = vec![crate::fix::Step::Network(Box::new(undo))];
            crate::applied::Applied {
                id: SERVICE.into(),
                at: 1_797_500_000,
                title: "NetworkManager is unavailable".into(),
                label: "Start NetworkManager…".into(),
                root: true,
                undo: steps,
                kept: vec![],
                network_adapters: None,
            }
            .show_in(&mut report);
        } else {
            health.available = false;
            health.problems.push(problem);
        }
    } else {
        let repaired = fixed.contains(CONFLICT);
        let local = Endpoint {
            adapter: Adapter::Ethernet,
            interface: "lan-demo".into(),
            ifindex: 5,
            path: "/example/Devices/5".into(),
            current_mac: Some("02:00:00:00:00:05".into()),
            permanent_mac: Some("02:00:00:00:00:05".into()),
            addresses: vec!["198.18.0.8/23".into()],
            gateway: None,
            metric: None,
            arp_ignore: Some(u8::from(repaired)),
            arp_announce: Some(2 * u8::from(repaired)),
        };
        problem.local = Some(local.clone());
        problem.address = Some([198, 18, 0, 8].into());
        problem.times_ms = vec![1_797_500_000_015];
        problem.dhcp = true;
        if !fixed.contains(ROUTE) {
            if example == "network-renew" || repaired {
                problem.id = ROUTE.into();
                problem.issue = Issue::MissingRoute;
                problem.action = Some(Action::Renew);
            } else {
                problem.id = CONFLICT.into();
                problem.issue = Issue::SelfConflict;
                problem.action = Some(Action::LimitArp);
                problem.conflict_mac = Some("02:00:00:00:01:09".into());
                problem.peer = Some(Endpoint {
                    adapter: Adapter::Wifi,
                    interface: "wifi-demo".into(),
                    ifindex: 9,
                    path: "/example/Devices/9".into(),
                    current_mac: problem.conflict_mac.clone(),
                    permanent_mac: Some("02:00:00:00:00:09".into()),
                    addresses: vec!["198.18.1.10/23".into()],
                    gateway: Some("198.18.0.1".into()),
                    metric: Some(600),
                    arp_ignore: Some(0),
                    arp_announce: Some(0),
                });
            }
            problem.incident = problem.id.clone();
            health.problems.push(problem);
        }
        if example == "network" {
            let dns = Endpoint {
                interface: "usb-demo".into(),
                path: "/example/Devices/12".into(),
                ifindex: 12,
                current_mac: None,
                permanent_mac: None,
                addresses: vec!["192.0.2.10/24".into()],
                gateway: Some("192.0.2.1".into()),
                metric: Some(700),
                arp_ignore: None,
                arp_announce: None,
                ..local
            };
            health.problems.push(Problem {
                id: DNS.into(),
                incident: DNS.into(),
                issue: Issue::Dns,
                confidence: Confidence::Likely,
                current: true,
                local: Some(dns),
                peer: None,
                address: None,
                conflict_mac: None,
                times_ms: vec![1_797_500_001_230],
                dhcp: true,
                action: None,
            });
        }
    }
    crate::network::append(&mut report, health);
    report.set_aside(&crate::ignored::all());
    report
}

// Two saved repairs that a person can tell apart only by their order.
// No helper, saved files or device events take part.
#[cfg(debug_assertions)]
fn paired() -> bool {
    std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("network-pairs") && std::env::var("OLO_TEST_DESKTOP").as_deref() == Ok("1") && std::env::var("OLO_DOCTOR_HELPER").as_deref() == Ok("off")
}

pub fn report() -> Report {
    #[cfg(debug_assertions)]
    if paired() {
        let mut report = Report::default();
        for (i, suffix) in ["", ":saved:1"].into_iter().enumerate() {
            let receipt = serde_json::from_value(serde_json::json!({"generation": vec![i as u8; 32]})).expect("demo receipt");
            crate::applied::Applied {
                id: format!("{CONFLICT}{suffix}"),
                title: "Ethernet is interfering with Wi-Fi".into(),
                label: "Fix…".into(),
                root: true,
                at: 1_797_500_000,
                undo: vec![crate::fix::Step::Network(Box::new(crate::network::Repair::RestoreArp(receipt)))],
                kept: vec![],
                network_adapters: Some(["wlan0".into(), "enp4s0".into()]),
            }
            .show_in(&mut report);
        }
        return report;
    }
    if let Ok(example @ ("network" | "network-renew" | "network-manager" | "network-started")) = std::env::var("OLO_DOCTOR_DEMO").as_deref() {
        return network(example);
    }
    if let Some(offer) = std::env::var("OLO_DOCTOR_DEMO").unwrap_or_default().strip_prefix("sound-") {
        let mut r = Report::default();
        let arch = offer.starts_with("arch-");
        let (kernel, firmware) = if arch { ("linux-zen", "linux-firmware-cirrus") } else { ("kernel", "cirrus-audio-firmware") };
        let updates = match offer.trim_start_matches("arch-") {
            "kernel" => vec![kernel.into()],
            "firmware" => vec![firmware.into()],
            _ => vec![kernel.into(), firmware.into()],
        };
        if !FIXED.lock().unwrap_or_else(PoisonError::into_inner).contains("sound:builtin") {
            crate::checks::sound_finding(&mut r, vec!["Cirrus Logic CS42L43"], updates, arch.then_some(kernel), arch);
        }
        return r;
    }
    if std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("nvidia") {
        let mut r = Report::default();
        crate::checks::nvidia_demo(&mut r);
        return r;
    }
    if std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("fans") {
        let mut r = Report::default();
        if !FIXED.lock().unwrap_or_else(PoisonError::into_inner).contains("fans:missing") {
            r.findings.push(crate::checks::fan_offer(Vec::new()));
        }
        return r;
    }
    if std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("pqc") {
        let fixed = FIXED.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let a = crate::pqc::demo_audit();
        let mut r = Report::default();
        r.fine.push(Fine {
            title: "Olo uses post-quantum encryption".into(),
            detail: "TLS 1.3 X25519MLKEM768 + 256-bit AEAD, Rex QUIC ML-KEM-1024 + ML-DSA-87, SSH mlkem768x25519-sha256, Secret Service & prompts ML-KEM-1024 + XChaCha20-Poly1305, and 256-bit vaults and backups.".into(),
        });
        for l in &a.os_protected {
            r.fine.push(Fine { title: l.name.clone(), detail: l.detail.clone() });
        }
        for item in a.ssh_manual {
            r.findings.push(Finding { id: item.id, severity: Severity::Advice, title: item.name, detail: item.detail, fix: None });
        }
        for u in a.os_upgrades {
            if !fixed.contains(&u.id) {
                r.findings.push(Finding { id: u.id, severity: u.severity, title: u.title, detail: u.detail, fix: Some(u.fix) });
            }
        }
        r.findings.push(Finding {
            id: "pqc:ssh-keys".into(),
            severity: Severity::Problem,
            title: "An SSH key uses a weak legacy algorithm".into(),
            detail: "Found ~/.ssh/id_rsa.pub (RSA 2048-bit). Rotating an SSH key requires adding the new public key to GitHub and your servers before retiring the old one. Open the Post-Quantum Transition Wizard to generate a replacement Ed25519 key.".into(),
            fix: Some(Fix { label: "Open Transition Wizard…".into(), root: false, steps: vec![crate::fix::Step::OpenPqcWizard] }),
        });
        r.findings.push(Finding {
            id: "pqc:wireguard-psk".into(),
            severity: Severity::Problem,
            title: "WireGuard tunnel has no quantum-resistant pre-shared key".into(),
            detail: "WireGuard (wg0) relies on Curve25519 alone without a 256-bit PresharedKey, leaving recorded traffic vulnerable to quantum decryption. Adding a matching PresharedKey on both ends makes the tunnel post-quantum safe.".into(),
            fix: Some(Fix { label: "Open Transition Wizard…".into(), root: false, steps: vec![crate::fix::Step::OpenPqcWizard] }),
        });
        r.sort();
        return r;
    }
    // `OLO_DOCTOR_DEMO=limits`: the file limits alone, short and as they
    // should be (to look at their words at every scale).
    if std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("limits") {
        let mut r = Report::default();
        crate::checks::file_limits_demo(&mut r);
        r.sort();
        return r;
    }
    let fixed = FIXED.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut r = Report::default();
    crate::checks::damaged_backup(&mut r, &["Archive/Notes.txt".into()], Some(Fix { label: "Back Up Now".into(), root: false, steps: Vec::new() }));
    r.findings.push(finding("gpu:stuck:0000:01:00.0", Severity::Problem, crate::checks::stuck_title(), &crate::checks::stuck_detail("nvidia_drm"), None));
    crate::checks::login_handover(&mut r, "Olo's login screen didn't show 3 times in a row; the login screen was handed to another for this boot.");
    let (title, detail, label) = crate::checks::console_kept();
    r.findings.push(finding("gpu:console:0000:01:00.0", Severity::Advice, title, detail, Some((label, true))));
    crate::checks::older_follower(&mut r, "power-modes:follower-old", Vec::new());
    crate::checks::fedora_video(&mut r, Some((true, Vec::new())));
    // (Two paragraphs: the trouble, then what the fix does. With
    // `OLO_DOCTOR_DEMO=pieces-out`, the card for the module out of
    // this kernel in its place: where Preferences' button leads.)
    if std::env::var("OLO_DOCTOR_DEMO").is_ok_and(|v| v == "pieces-out") {
        crate::checks::large_pieces_kept_out(&mut r, "this kernel's pool isn't the one this was written for (as it comes, the 2 MB try's flags are 0x392cc2 and the 1 MB try's 0x392cc2)")
    } else {
        crate::checks::large_pieces_offer(&mut r, Vec::new())
    }
    r.findings.extend([
        // (The one fix no batch takes: no mark to check, a button of its
        // own.)
        crate::checks::desktop_first_offer(1000, false),
        finding(
            "tool:just",
            Severity::Suggestion,
            "Install just",
            "just runs a project's commands from its justfile, as make does without its quirks. From Fedora's repositories.",
            Some(("Install just", true)),
        ),
        finding(
            "brush-shell",
            Severity::Suggestion,
            "Use brush as your shell",
            "brush (github.com/reubeno/brush) is a shell compatible with bash, written in Rust as Olo is. New shells, Terminal's too, use it; bash scripts run as before, and it's undone with a button.",
            Some(("Use brush", true)),
        ),
        finding(
            crate::checks::START_UP_SCREEN,
            Severity::Suggestion,
            "Show Olo's start-up screen as the computer starts",
            "From the moment the computer starts until you log in, it shows the system's own logos. Olo's start-up screen (its wordmark and the row of icons lit as it starts) can show instead, at your screen's scale (200%), and asks a disk's password in Olo's field. It's made into the start-up image, which takes a minute or two; Olo Doctor can go back to the one before.",
            Some(("Use Olo's Start-Up Screen", true)),
        ),
    ]);
    crate::checks::offer_chime(&mut r, Vec::new());
    crate::checks::remapper(&mut r, "keyd", "a key remapping daemon", Vec::new(), (true, true), true, Vec::new());
    crate::checks::gnome_finding(&mut r, vec![crate::checks::Detail::Data("GNOME Online Accounts".into()), crate::checks::Detail::Data("gvfs".into())], true, Vec::new());
    crate::checks::test_desktops_finding(&mut r, vec![("lint-3".into(), 2.0 * 86400.0), ("shots".into(), 5.0 * 3600.0)], Vec::new());
    // (The file limits as Fedora comes, said by the checks' own words.)
    crate::checks::file_limits_demo(&mut r);
    if fixed.contains(UNDONE_WORKTRUNK) {
        r.findings.push(finding(
            WORKTRUNK,
            Severity::Suggestion,
            "Make worktrunk's worktrees where Terminal does",
            "worktrunk (wt) makes a repository's worktrees beside it; Terminal makes them in ~/src/worktrees/<repository>/<branch>. One place for both.",
            Some(("Use Terminal's Place", false)),
        ));
    } else {
        let title = "worktrunk's worktrees are where Terminal makes them".to_owned();
        r.fine.push(Fine { title: title.clone(), detail: "In ~/src/worktrees/<repository>/<branch>, as Preferences ▸ Terminal has it.".into() });
        r.undo.push(Undo { id: "undo:worktrunk-place".into(), title, fix: Fix { label: "Put It Back".into(), root: false, steps: Vec::new() } });
    }
    r.findings.retain(|f| !fixed.contains(&f.id));
    for (title, detail) in [
        ("Olo's udev rules are installed and current", "Input devices, the presence sensor and security keys."),
        ("rtkit is running", "Olo's frames and voice processing can ask for realtime."),
        ("The Wi-Fi heals itself", "Olo's Wi-Fi healer is running."),
        ("Bluetooth's hardware answers", ""),
        ("Temporary files are on disk", "TMPDIR is /var/tmp/kim."),
        ("Token Manager's gateway is running", "On port 17891."),
        ("just is installed", "just runs a project's commands. It's in /usr/bin."),
    ] {
        r.fine.push(Fine { title: title.into(), detail: detail.into() });
    }
    if !crate::ignored::path().exists() {
        let _ = crate::ignored::set("gnome:services", true);
    }
    r.set_aside(&crate::ignored::all());
    r.sort();
    r
}

/// `OLO_DOCTOR_DEMO=slow`: a fix here says what it is doing and takes
/// four minutes over it, so a fix that has been at it a while (and one
/// that may never end) can be looked at.
pub fn slow() -> bool {
    std::env::var("OLO_DOCTOR_DEMO").as_deref() == Ok("slow")
}

/// What a fix does here: nothing, after a moment (`said`: its word of
/// what it is doing, where it is `slow`).
pub fn fix(id: &str, said: &mut dyn FnMut(String)) -> Vec<Result<(), String>> {
    #[cfg(debug_assertions)]
    if paired() {
        return vec![Err("The network repair was canceled.".into())];
    }
    if slow() {
        said("Writing what it changes".into());
        std::thread::sleep(Duration::from_secs(240));
    }
    std::thread::sleep(Duration::from_millis(900));
    if id == "video:intel" {
        return vec![Err("RPM Fusion's repository couldn't be reached: no network.".into())];
    }
    let mut fixed = FIXED.lock().unwrap_or_else(PoisonError::into_inner);
    match id {
        "undo:worktrunk-place" => _ = fixed.insert(UNDONE_WORKTRUNK.into()),
        STOP => {
            fixed.remove(SERVICE);
            fixed.insert(STOP.into());
        }
        WORKTRUNK => _ = fixed.remove(UNDONE_WORKTRUNK),
        _ => _ = fixed.insert(id.into()),
    }
    vec![Ok(())]
}
