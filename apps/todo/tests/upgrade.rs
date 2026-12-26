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

/// The service is reading a list when the upgrade comes, and then the
/// notification centre is slow to answer. Before the new version starts,
/// both reminders due are shown and kept as shown, and the Done pressed on
/// the first is done: the new version wouldn't hear of it.
#[test]
fn a_list_being_read_is_finished_first() {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-todo"));
    let rent = service.write("lists/home/bread.ics", &due("Bread", 10)).with_file_name("rent.ics");
    fifo(&rent);
    service.the_centre_is_busy();
    start(&mut service);
    let reading = service.reads(rent.clone());
    service.upgrade();
    service.waits();
    service.presses("done");
    reading.gives(&due("Rent", 20));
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
    let rent = service.write("lists/home/displayname", "Home").with_file_name("rent.ics");
    fifo(&rent);
    start(&mut service);
    let _reading = service.reads(rent);
    service.upgrade();
    service.waits();
    assert_eq!(service.end(), Some(libc::SIGTERM));
    assert!(!service.marker().exists(), "its marker stays");
}
