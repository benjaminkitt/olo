//! To-Do's reminders service upgraded in place (`tools/dev/test_upgrade.rs`).

#[allow(dead_code)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_upgrade.rs"]
mod test_upgrade;

use std::{ffi::OsStr, path::PathBuf};

use test_upgrade::{Service, fifo};

/// A to-do whose reminder came `minutes` before the service's now.
fn due(title: &str, minutes: u32) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Olo//Test//EN\r\nBEGIN:VTODO\r\nUID:{title}\r\nDTSTAMP:20261118T090000Z\r\nSUMMARY:{title}\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;VALUE=DATE-TIME:20261118T09{:02}00Z\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
        60 - minutes
    )
}

fn start(service: &mut Service) {
    let lists = service.at("lists");
    service.start(&[("OLO_TODO_DIR", lists.as_os_str()), ("OLO_TODO_NOW", OsStr::new("2026-11-18T10:00"))]);
}

/// The reminders it keeps as shown.
fn kept(service: &Service) -> String {
    std::fs::read_to_string(service.at("state/olo/todo-reminders.json")).unwrap()
}

#[test]
fn an_old_reminders_done_cannot_check_off_tomorrows_task() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    let today = due("Call", 20).replace("BEGIN:VALARM", "DUE:20261118T110000Z\r\nBEGIN:VALARM");
    let path = service.write("lists/home/call.ics", &today);
    service.the_centre_is_busy();
    service.presses("done");
    start(&mut service);
    assert_eq!(service.shows(), "Call");
    let tomorrow = today.replace("20261118", "20261119");
    std::fs::write(&path, &tomorrow).unwrap();
    service.upgrade();
    service.waits_for_the_centre();
    service.the_centre_answers();
    service.becomes_new();
    assert_eq!(std::fs::read_to_string(path).unwrap(), tomorrow);
}

#[test]
fn a_reminder_addresses_the_right_list_when_uids_coincide() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    let home = due("Call", 20).replace("20261118", "20261119");
    let a = service.write("lists/home/call.ics", &home);
    let b = service.write("lists/work/call.ics", &due("Call", 10).replace("SUMMARY:Call", "SUMMARY:Call Alex"));
    service.presses("done");
    start(&mut service);
    assert_eq!(service.shows(), "Call Alex");
    service.upgrade();
    service.becomes_new();
    assert_eq!(std::fs::read_to_string(a).unwrap(), home);
    assert!(std::fs::read_to_string(b).unwrap().contains("STATUS:COMPLETED"));
}

#[test]
fn a_saved_snooze_does_not_follow_a_new_due_or_reminder_time() {
    let today = due("Call", 20).replace("BEGIN:VALARM", "DUE:20261118T110000Z\r\nBEGIN:VALARM");
    let mut results = Vec::new();
    for revised in [today.replace("DUE:20261118", "DUE:20261119"), today.replace("20261118T094000Z", "20261119T094000Z")] {
        let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
        service.write("lists/home/call.ics", &today);
        service.presses("later");
        start(&mut service);
        assert_eq!(service.shows(), "Call");
        service.upgrade();
        service.becomes_new();

        // Bring the saved snooze into the past, then change the task
        // while the service is stopped. Bread is the next real alarm.
        let mut state: serde_json::Value = serde_json::from_str(&kept(&service)).unwrap();
        assert!(state["snoozed"]["Call"].is_number());
        state["snoozed"]["Call"] = olo_todo::item::moment("20261118T095500Z").unwrap().as_second().into();
        service.write("state/olo/todo-reminders.json", &state.to_string());
        service.write("lists/home/call.ics", &revised);
        service.write("lists/home/bread.ics", &due("Bread", 1));
        service.goes_on();
        results.push(service.shows());
    }
    assert_eq!(results, ["Bread", "Bread"]);
}

#[test]
fn a_snooze_survives_a_matching_uid_arriving_or_leaving() {
    let mut orders = Vec::new();
    for second_at_start in [false, true] {
        let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
        let other = due("Call", 20).replace("20261118", "20261119").replace("SUMMARY:Call", "SUMMARY:Call Alex");
        service.write("lists/home/call.ics", &due("Call", 20));
        if second_at_start {
            service.write("lists/work/call.ics", &other);
        }
        service.presses("later");
        start(&mut service);
        assert_eq!(service.shows(), "Call");
        service.upgrade();
        service.becomes_new();

        // The 9:40 reminder was already shown. Only its 9:55 snooze
        // belongs between the 9:50 and 9:59 reminders on restart.
        let mut state: serde_json::Value = serde_json::from_str(&kept(&service)).unwrap();
        let snoozes = state["snoozed"].as_object_mut().unwrap();
        assert_eq!(snoozes.len(), 1);
        *snoozes.values_mut().next().unwrap() = olo_todo::item::moment("20261118T095500Z").unwrap().as_second().into();
        service.write("state/olo/todo-reminders.json", &state.to_string());
        if second_at_start {
            std::fs::remove_file(service.at("lists/work/call.ics")).unwrap();
        } else {
            service.write("lists/work/call.ics", &other);
        }
        service.write("lists/home/bread.ics", &due("Bread", 10));
        service.write("lists/home/rent.ics", &due("Rent", 1));
        service.goes_on();
        orders.push((service.shows(), service.shows()));
    }
    assert_eq!(orders, [("Bread".to_owned(), "Call".to_owned()), ("Bread".to_owned(), "Call".to_owned())]);
}

#[test]
fn an_older_services_snooze_still_rings_once() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    let at = |text| olo_todo::item::moment(text).unwrap().as_second();
    let original = at("20261118T094000Z");
    let later = at("20261118T095500Z");
    let state = serde_json::json!({"fired":{format!("Call@{original}"):original},"snoozed":{"Call":later}});
    service.write("state/olo/todo-reminders.json", &state.to_string());
    service.write("lists/home/call.ics", &due("Call", 20));
    service.write("lists/home/bread.ics", &due("Bread", 1));
    start(&mut service);
    assert_eq!(service.shows(), "Call");
    assert_eq!(service.shows(), "Bread");
    service.upgrade();
    service.becomes_new();
    service.write("lists/home/rent.ics", &due("Rent", 2));
    service.goes_on();
    assert_eq!(service.shows(), "Rent");
}

/// Left on the old version, the service is stopped by olo-session 90 s
/// later. The second upgrade is the new version's own. A reminder shown
/// before an upgrade isn't shown again after it.
#[test]
fn an_idle_service_becomes_each_new_version() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    service.write("lists/home/rent.ics", &due("Rent", 20));
    start(&mut service);
    assert_eq!(service.shows(), "Rent");
    for next in ["Bread", "Milk"] {
        service.upgrade();
        assert_eq!(service.becomes_new(), Vec::<PathBuf>::new(), "files left open for the new version");
        service.write(&format!("lists/home/{next}.ics"), &due(next, 10));
        service.goes_on();
        assert_eq!(service.shows(), next);
    }
}

/// Hold a regular task open for a writer until this service requests a
/// read. Linux tells the holder that the reader is waiting by asking to
/// downgrade the lease. Closing the writer releases the reader.
fn start_reading(service: &mut Service, path: &std::path::Path) -> std::fs::File {
    use std::{
        os::fd::AsRawFd,
        time::{Duration, Instant},
    };
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let fd = file.as_raw_fd();
    // As in olo-files, ask for SIGCONT instead of the terminating SIGIO.
    const F_SETSIG: libc::c_int = 10;
    // SAFETY: our fixture owns the file and the descriptor remains open.
    unsafe {
        assert_eq!(libc::fcntl(fd, F_SETSIG, libc::SIGCONT), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0, "{}", std::io::Error::last_os_error());
    }
    start(service);
    let deadline = Instant::now() + olo_kit::lint::HANG_GUARD;
    loop {
        // SAFETY: file still owns this descriptor.
        let lease = unsafe { libc::fcntl(fd, libc::F_GETLEASE) };
        if lease == libc::F_RDLCK {
            return file;
        }
        assert_eq!(lease, libc::F_WRLCK, "lost the task lease");
        assert!(Instant::now() < deadline, "the service never opened the task");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The service is reading a list when the upgrade comes, and then the
/// notification centre is slow to answer. Before the new version starts,
/// both reminders due are shown and kept as shown, and the Done pressed on
/// the first is done: the new version wouldn't hear of it.
#[test]
fn a_list_being_read_is_finished_first() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    service.write("lists/home/bread.ics", &due("Bread", 10));
    let rent = service.write("lists/home/rent.ics", &due("Rent", 20));
    // Neither a stray pipe nor a pipe under a metadata name should
    // keep the service from reading the actual tasks in this list.
    for name in ["stray.ics", "color", "displayname", "olo-sections"] {
        fifo(&rent.with_file_name(name));
    }
    service.the_centre_is_busy();
    let reading = start_reading(&mut service, &rent);
    service.upgrade();
    service.waits();
    service.presses("done");
    drop(reading);
    assert_eq!(service.shows(), "Rent");
    service.waits_for_the_centre();
    service.the_centre_answers();
    service.becomes_new();
    assert_eq!(service.showed(), ["Bread"]);
    assert!(kept(&service).contains("Rent") && kept(&service).contains("Bread"), "{}", kept(&service));
    let rent = std::fs::read_to_string(rent).unwrap();
    assert!(rent.contains("STATUS:COMPLETED"), "{rent}");
}

/// Logging out ends a service that an upgrade waits for as quickly as any
/// other, and no marker stays to speak for the next process with its id.
#[test]
fn sigterm_still_ends_a_service_that_an_upgrade_waits_for() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    let rent = service.write("lists/home/rent.ics", &due("Rent", 20));
    let _reading = start_reading(&mut service, &rent);
    service.upgrade();
    service.waits();
    assert_eq!(service.end(), Some(libc::SIGTERM));
    assert!(!service.marker().exists(), "its marker stays");
}
