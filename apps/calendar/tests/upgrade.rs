//! Calendar's reminders service upgraded in place
//! (`tools/dev/test_upgrade.rs`), with a CalDAV server of the test's own.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_upgrade.rs"]
mod test_upgrade;

use std::path::{Path, PathBuf};

use jiff::{Timestamp, ToSpan as _};
use olo_calendar::{
    account::{Account, Provider, Secret, connect},
    standin::Standin,
    store::Kept,
};
use test_upgrade::{Gate, Service};

/// An event `minutes` from now, whose reminder came already.
fn soon(title: &str, minutes: i64) -> String {
    let at = |minutes: i64| (Timestamp::now() + minutes.minutes()).strftime("%Y%m%dT%H%M%SZ").to_string();
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Olo//Test//EN\r\nBEGIN:VEVENT\r\nUID:{title}\r\nDTSTAMP:{}\r\nDTSTART:{}\r\nDTEND:{}\r\nSUMMARY:{title}\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT2H\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        at(0),
        at(minutes),
        at(minutes + 60)
    )
}

/// The account of `user` at `address`, and its secret kept.
fn account(service: &Service, user: &str, address: &str) -> Account {
    let account = Account { provider: Provider::Other, address: user.into(), server: format!("http://{address}/") };
    let secret = account.id().replace(|c: char| !c.is_ascii_alphanumeric() && !"-.@".contains(c), "_");
    service.write(&format!("secrets/{secret}.json"), &serde_json::to_string(&Secret::Password("standin".into())).unwrap());
    account
}

fn server(user: &str) -> Standin {
    let server = Standin::start(user, "standin");
    server.add_calendar("work", "Work", None);
    server
}

/// The service, its account's server, and the gate it reaches it through.
fn set_up() -> (Service, Standin, Gate) {
    let service = Service::new(env!("CARGO_BIN_EXE_olo-calendar"));
    let server = server("ada");
    let gate = Gate::to(format!("127.0.0.1:{}", server.port));
    service.write("accounts.json", &serde_json::to_string(&[account(&service, "ada", &gate.address)]).unwrap());
    (service, server, gate)
}

fn start(service: &mut Service) {
    let (accounts, secrets) = (service.at("accounts.json"), service.at("secrets"));
    service.start(&[("OLO_CALENDAR_ACCOUNTS", accounts.as_os_str()), ("OLO_CALENDAR_SECRETS", secrets.as_os_str())]);
}

/// Everything kept in `dir` and its folders.
fn text_in(dir: &Path) -> String {
    let entries = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path());
    entries.map(|p| if p.is_dir() { text_in(&p) } else { std::fs::read_to_string(p).unwrap() }).collect()
}

/// Left on the old version, the service is stopped by olo-session 90 s
/// later. The second upgrade is the new version's own. A reminder shown
/// before an upgrade isn't shown again after it, also where the one kept as
/// shown took the place of one long over.
#[test]
fn an_idle_service_becomes_each_new_version() {
    let (mut service, server, _gate) = set_up();
    service.write("state/olo/calendar/reminded.json", r#"{"long over": 0}"#);
    server.put("work", "review.ics", &soon("Review", 20));
    start(&mut service);
    assert_eq!(service.shows(), "Review");
    for next in ["Lunch", "Tea"] {
        service.upgrade();
        assert_eq!(service.becomes_new(), Vec::<PathBuf>::new(), "files left open for the new version");
        if next == "Tea" {
            // Older releases recorded the event URL, its start and its alarm offset.
            let seconds = |when: &olo_calendar::event::When| when.moment(&jiff::tz::TimeZone::UTC).timestamp().as_second();
            let mut shown = std::collections::BTreeMap::new();
            for item in Kept::load_all(&service.at("cache/olo/calendar"))[0].events() {
                shown.insert(format!("{}|{}|7200", item.href, seconds(&item.event.start)), seconds(&item.event.end));
            }
            service.write("state/olo/calendar/reminded.json", &serde_json::to_string(&shown).unwrap());
        }
        server.put("work", &format!("{next}.ics"), &soon(next, 40));
        service.goes_on();
        assert_eq!(service.shows(), next);
    }
}

/// The first account's server hasn't answered yet when the upgrade comes.
/// What it answers is kept, and the new version shows what is due. The
/// second account isn't asked before the upgrade. Its server has cancelled
/// an event that the service still keeps, so nobody is reminded of it.
#[test]
fn a_sync_under_way_is_finished_first() {
    let (mut service, ada, gate) = set_up();
    ada.put("work", "review.ics", &soon("Review", 20));
    let bea = server("bea");
    let accounts = [account(&service, "ada", &gate.address), account(&service, "bea", &format!("127.0.0.1:{}", bea.port))];
    service.write("accounts.json", &serde_json::to_string(&accounts).unwrap());
    bea.put("work", "dentist.ics", &soon("Dentist", 10));
    let connection = connect(&accounts[1], &Secret::Password("standin".into()));
    for calendar in connection.calendars(&accounts[1].start()).unwrap() {
        let mut kept = Kept::new(&accounts[1].id(), &calendar);
        kept.sync(&connection).unwrap();
        kept.save(&service.at("cache/olo/calendar")).unwrap();
    }
    bea.remove("work", "dentist.ics");
    gate.hold_at("REPORT");
    start(&mut service);
    service.is_held_at(&gate);
    service.upgrade();
    service.waits();
    gate.open();
    service.becomes_new();
    assert_eq!(service.showed(), [""; 0]);
    assert!(text_in(&service.at("cache")).contains("SUMMARY:Review"), "the calendar isn't kept");
    service.goes_on();
    // (The dentist's would come first.)
    assert_eq!(service.shows(), "Review");
}

/// The notification centre is slow to answer when the upgrade comes. The
/// second reminder is kept as shown already, so the new version wouldn't
/// show it: it is sent first.
#[test]
fn reminders_still_to_send_are_sent_first() {
    let (mut service, server, _gate) = set_up();
    server.put("work", "review.ics", &soon("Review", 20));
    server.put("work", "lunch.ics", &soon("Lunch", 40));
    service.the_centre_is_busy();
    start(&mut service);
    assert_eq!(service.shows(), "Review");
    service.upgrade();
    service.waits();
    service.waits_for_the_centre();
    service.the_centre_answers();
    service.becomes_new();
    assert_eq!(service.showed(), ["Lunch"]);
}
