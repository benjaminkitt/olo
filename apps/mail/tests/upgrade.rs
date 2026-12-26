//! Mail's service upgraded in place (`tools/dev/test_upgrade.rs`), with an
//! IMAP server of the test's own.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_upgrade.rs"]
mod test_upgrade;

use std::{ffi::OsStr, fs::TryLockError};

use olo_mail::standin::{Server, ago};
use test_upgrade::{Gate, Service};

fn from(name: &str) -> String {
    format!("From: {name} <{name}@example.com>\r\nTo: me@example.com\r\nSubject: Hello\r\nMessage-ID: <{name}@example.com>\r\n\r\nHello.\r\n")
}

/// Mail's accounts from now on: these alone.
fn set_accounts(service: &Service, names: &[&str]) {
    let all: Vec<String> = names.iter().map(|name| format!(r#"{{"provider": "gmail", "address": "{name}@example.com"}}"#)).collect();
    let new = service.write("accounts.new", &format!("[{}]", all.join(",")));
    std::fs::rename(new, service.at("accounts.json")).unwrap();
}

/// The service with the first sync of each account done. It waits for new
/// mail (IDLE), and hears of none before `gate` is told what to do next.
/// Every account reads the same mailbox.
fn started(names: &[&str]) -> (Service, Server, Gate) {
    let mut service = Service::new(env!("CARGO_BIN_EXE_olo-mail"));
    let server = Server::start(vec![(ago(3600), from("Old"))]);
    let gate = Gate::to(server.address());
    set_accounts(&service, names);
    let (accounts, store, secrets) = (service.at("accounts.json"), service.at("mail"), service.at("secrets"));
    gate.hold_at("IDLE");
    service.start(&[("OLO_MAIL_ACCOUNTS", accounts.as_os_str()), ("OLO_MAIL_SECRETS", secrets.as_os_str()), ("OLO_MAIL_STORE", store.as_os_str()), ("OLO_MAIL_IMAP", OsStr::new(&gate.address))]);
    for _ in names {
        service.is_held_at(&gate);
    }
    (service, server, gate)
}

/// Mail's window keeps the mail in step itself as soon as no service holds
/// this lock, and then there are two of them.
fn assert_the_store_is_held(service: &Service) {
    let lock = std::fs::File::open(service.at("mail/service.lock")).unwrap();
    assert!(matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)), "no service holds the store");
}

/// Left on the old version, the service is stopped by olo-session 90 s
/// later. The second upgrade is the new version's own. The store is held
/// throughout, and a message told of before an upgrade isn't told of again.
#[test]
fn an_idle_service_becomes_each_new_version() {
    let (service, server, gate) = started(&["me"]);
    gate.open();
    server.deliver(&from("Ada"));
    assert_eq!(service.shows(), "Ada");
    for next in ["Bea", "Cleo"] {
        service.upgrade();
        assert_eq!(service.becomes_new(), [service.at("mail/service.lock")], "files left open for the new version");
        assert_the_store_is_held(&service);
        server.deliver(&from(next));
        service.goes_on();
        assert_eq!(service.shows(), next);
        assert_the_store_is_held(&service);
    }
}

/// The server hasn't sent the new messages yet when the upgrade comes, and
/// then the notification centre is slow to answer. Both messages are kept
/// and told of before the new version starts: that one finds them in the
/// store, and takes them to be told of already.
#[test]
fn a_sync_under_way_is_finished_first() {
    let (service, server, gate) = started(&["me"]);
    server.deliver(&from("Ada"));
    server.deliver(&from("Bea"));
    gate.hold_at("FETCH");
    service.is_held_at(&gate);
    service.upgrade();
    service.waits();
    assert_the_store_is_held(&service);
    service.the_centre_is_busy();
    gate.open();
    let mut shown = vec![service.shows()];
    service.waits_for_the_centre();
    service.the_centre_answers();
    service.becomes_new();
    shown.extend(service.showed());
    shown.sort();
    assert_eq!(shown, ["Ada", "Bea"]);
}

/// One of two accounts is turned off while the upgrade waits for both. What
/// the server still sends for it isn't told of.
#[test]
fn an_account_turned_off_meanwhile_tells_of_nothing() {
    let (service, server, gate) = started(&["me", "you"]);
    server.deliver(&from("Ada"));
    gate.hold_at("FETCH");
    service.is_held_at(&gate);
    service.is_held_at(&gate);
    service.upgrade();
    service.waits();
    set_accounts(&service, &["me"]);
    service.lets_go_at(&gate);
    gate.open();
    service.becomes_new();
    // (Told of once for each account that has it.)
    assert_eq!(service.showed(), ["Ada"]);
}

/// The only account is turned off while its server doesn't answer: the
/// upgrade has nothing left to wait for.
#[test]
fn an_account_turned_off_meanwhile_isn_t_waited_for() {
    let (service, server, gate) = started(&["me"]);
    server.deliver(&from("Ada"));
    gate.hold_at("FETCH");
    service.is_held_at(&gate);
    service.upgrade();
    service.waits();
    set_accounts(&service, &[]);
    service.becomes_new();
}

/// An upgrade whose program can't be started leaves the service as it was:
/// it holds the store, hears of new mail, and takes the next upgrade.
#[test]
fn a_new_version_that_can_t_start_leaves_the_service_running() {
    let (service, server, gate) = started(&["me"]);
    gate.hold_at("IDLE");
    service.upgrade_to_a_broken_one();
    // (It signs in again.)
    service.is_held_at(&gate);
    gate.open();
    assert!(!service.marker().exists(), "it still says that an upgrade waits for it");
    assert_the_store_is_held(&service);
    server.deliver(&from("Ada"));
    assert_eq!(service.shows(), "Ada");
    service.upgrade();
    service.becomes_new();
}
