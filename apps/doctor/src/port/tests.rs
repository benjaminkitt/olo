use super::*;

#[test]
fn a_dock_swap_during_enrollment_blocks_the_one_time_fallback() {
    let dir = crate::test_dir::new("doctor-bolt-");
    let root = dir.path();
    let port = root.join("sys/bus/thunderbolt/devices/0-1");
    fs::create_dir_all(&port).unwrap();
    fs::write(port.join("authorized"), "0").unwrap();
    fs::write(port.join("unique_id"), "dock-a").unwrap();
    let Step::AllowThunderbolt { device, uid, seen } = waiting(root, "0-1".into()).unwrap() else { unreachable!() };
    let result = authorize(root, &device, &uid, &seen, |id| {
        assert_eq!(id, "dock-a");
        fs::write(port.join("unique_id"), "dock-b").unwrap();
        Err("not remembered".into())
    });
    assert!(result.is_err());
    assert_eq!(fs::read(port.join("authorized")).unwrap(), b"0");
    assert!(authorize(root, &device, &uid, &seen, |_| panic!("enrolled a replacement")).is_err());

    // A UID-less device can still be let in once, but an identical
    // occupant of that route cannot inherit the pending choice.
    fs::remove_file(port.join("unique_id")).unwrap();
    let Step::AllowThunderbolt { device, uid, seen } = waiting(root, "0-1".into()).unwrap() else { unreachable!() };
    fs::rename(&port, root.join("unplugged")).unwrap();
    fs::create_dir_all(&port).unwrap();
    fs::write(port.join("authorized"), "0").unwrap();
    assert!(authorize(root, &device, &uid, &seen, |_| panic!()).is_err());
    assert_eq!(fs::read(port.join("authorized")).unwrap(), b"0");
    let Step::AllowThunderbolt { device, uid, seen } = waiting(root, "0-1".into()).unwrap() else { unreachable!() };
    authorize(root, &device, &uid, &seen, |_| panic!()).unwrap();
    assert_eq!(fs::read(port.join("authorized")).unwrap(), b"1");
}

#[test]
fn a_receiver_without_a_distinct_serial_cannot_claim_an_earlier_receivers_undo() {
    for serial in ["", "0000000000", "shared"] {
        let dir = crate::test_dir::new("doctor-receiver-identity-");
        let root = dir.path();
        let path = Path::new("/sys/bus/usb/devices/2-1/power/control");
        let plug = |port: &str| {
            let usb = root.join("sys/bus/usb/devices").join(port);
            fs::create_dir_all(usb.join("power")).unwrap();
            fs::write(usb.join("idVendor"), "1234").unwrap();
            fs::write(usb.join("idProduct"), "abcd").unwrap();
            fs::write(usb.join("serial"), serial).unwrap();
            fs::write(usb.join("power/control"), "auto").unwrap();
            usb
        };
        let first = plug("2-1");
        let duplicate = (serial == "shared").then(|| plug("3-2"));
        let inverse = Power::read(root, path).unwrap().apply(root, path, "on").unwrap().unwrap();
        fs::write(first.join("power/control"), "on").unwrap();
        assert!(ready(root, &inverse));
        if let Some(other) = duplicate {
            fs::remove_dir_all(other).unwrap();
        }
        fs::rename(&first, root.join("removed")).unwrap();
        let control = plug("2-1").join("power/control");
        fs::write(&control, "on").unwrap();
        assert!(!ready(root, &inverse), "replacement used serial {serial:?}");
        let Step::UsbPower { value, check, .. } = inverse else { unreachable!() };
        assert!(check.apply(root, path, &value).is_err());
        assert_eq!(fs::read(control).unwrap(), b"on");
    }
}

#[test]
fn usb_power_checks_the_attachment_and_keeps_the_original_undo() {
    let dir = crate::test_dir::new("doctor-usb-");
    let root = dir.path();
    let path = Path::new("/sys/bus/usb/devices/2-1/power/control");
    let usb = root.join("sys/bus/usb/devices/2-1");
    let control = usb.join("power/control");
    let plug = |serial| {
        fs::create_dir_all(usb.join("power")).unwrap();
        fs::write(usb.join("idVendor"), "1234").unwrap();
        fs::write(usb.join("idProduct"), "abcd").unwrap();
        fs::write(usb.join("serial"), serial).unwrap();
        fs::write(&control, "auto").unwrap();
    };
    plug("receiver-private-189");
    let check = Power::read(root, path).unwrap();
    let inverse = check.apply(root, path, "on").unwrap().unwrap();
    assert!(fs::read(&control).unwrap().starts_with(b"on"));
    // A regular fixture file does not implement sysfs store/show.
    fs::write(&control, "on").unwrap();
    assert!(check.apply(root, path, "on").unwrap().is_none());
    let receipt = serde_json::to_string(&inverse).unwrap();
    assert!(!receipt.contains("receiver-private-189"), "the USB serial leaked into the saved step");
    let report = crate::checks::Report {
        undo: vec![crate::checks::Undo { id: "applied:autosuspend:2-1".into(), title: "Receiver".into(), fix: crate::checks::Fix { label: "Undo".into(), root: true, steps: vec![inverse.clone()] } }],
        ..Default::default()
    };
    assert!(!serde_json::to_string(&report).unwrap().contains("receiver-private-189"));
    let Step::UsbPower { path, check, value } = serde_json::from_str(&receipt).unwrap() else { unreachable!() };
    fs::rename(&usb, root.join("absent")).unwrap();
    assert!(check.apply(root, &path, &value).is_err());
    plug("two");
    fs::write(&control, "on").unwrap();
    assert!(check.apply(root, &path, &value).is_err());
    assert_eq!(fs::read(&control).unwrap(), b"on");
    fs::rename(&usb, root.join("other")).unwrap();
    plug("receiver-private-189");
    fs::write(&control, "on").unwrap();
    // Two receivers advertise the same serial. Neither can vouch
    // for the identity of a receiver at a reused port.
    let other = root.join("sys/bus/usb/devices/3-2");
    fs::create_dir_all(&other).unwrap();
    for name in ["idVendor", "idProduct", "serial"] {
        fs::copy(usb.join(name), other.join(name)).unwrap();
    }
    assert!(check.apply(root, &path, &value).is_err());
    assert_eq!(fs::read(&control).unwrap(), b"on");
    fs::remove_dir_all(other).unwrap();
    check.apply(root, &path, &value).unwrap();
    assert_eq!(fs::read(&control).unwrap(), b"auto");
    assert_eq!(fs::read(root.join("other/power/control")).unwrap(), b"on");
}

#[test]
fn restoring_the_old_input_rule_leaves_a_later_file_alone() {
    let dir = crate::test_dir::new("doctor-migrated-rule-");
    let root = dir.path();
    let path = Path::new("/etc/udev/rules.d/71-olo-input.rules");
    let old = root.join(path.strip_prefix("/").unwrap());
    let restore = Step::WriteFile { path: path.into(), content: "earlier rule".into(), mode: 0o644 };
    assert!(ready(root, &restore));
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, "administrator edit").unwrap();
    assert!(!ready(root, &restore));
    assert!(undo_steps(root, "rule:input", &[restore]).is_none());
    assert_eq!(fs::read(&old).unwrap(), b"administrator edit");
}

#[test]
fn a_controller_only_request_from_an_older_window_is_not_a_graphics_fix() {
    let dir = crate::test_dir::new("doctor-legacy-pci-");
    let root = dir.path();
    let slot = root.join("sys/bus/pci/devices/0000:11:00.0");
    fs::create_dir_all(slot.join("power")).unwrap();
    fs::write(slot.join("power/control"), "auto").unwrap();

    // The older window could send just this step if no hubs were listed.
    let request: Step = serde_json::from_str(r#"{"WriteSysfs":{"path":"/sys/bus/pci/devices/0000:11:00.0/power/control","value":"on"}}"#).unwrap();
    fs::write(slot.join("class"), "0x0c0330").unwrap();
    assert!(!ready(root, &request));
    fs::remove_file(slot.join("class")).unwrap();
    assert!(!ready(root, &request));

    let gpu = root.join("sys/bus/pci/devices/0000:10:00.0");
    fs::create_dir_all(gpu.join("power")).unwrap();
    fs::write(gpu.join("class"), "0x030200").unwrap();
    fs::write(gpu.join("power/control"), "on").unwrap();
    for value in ["auto", "on"] {
        assert!(ready(root, &Step::WriteSysfs { path: "/sys/bus/pci/devices/0000:10:00.0/power/control".into(), value: value.into() }));
    }
}
