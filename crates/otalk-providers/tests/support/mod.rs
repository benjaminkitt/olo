//! Disposable native sources with a fixed week. Both servers bind only
//! to loopback. The fixtures never look up accounts or ask for secrets.

use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

use olo_calendar::{dav, standin::Standin, store::Kept};
use olo_mail::{Account, Auth, Folder, Provider, Server, Session, Store, standin, sync};

pub const NOW: i64 = 1_772_625_600;
pub const HANG_GUARD: Duration = Duration::from_secs(60);

pub fn calendar(ics: &str, read_only: bool) -> (Standin, dav::Server, Kept) {
    let standin = Standin::start("rae@example.test", "standin");
    standin.add_calendar("project", "Project", None);
    standin.set_read_only("project", read_only);
    standin.put("project", "weekly.ics", ics);
    let server = dav::Server::new(standin.auth());
    let collection = server.calendars(&standin.url()).unwrap().remove(0);
    let mut kept = Kept::new("rae", &collection);
    kept.sync(&server).unwrap();
    (standin, server, kept)
}

pub fn mail(path: &Path) -> (Store, Account, Folder) {
    let account = Account { provider: Provider::Gmail, address: "rae@example.test".into() };
    let store = Store::at(path);
    let imap = standin::Server::start(Vec::new());
    imap.account(&account.address, true);
    let raw =
        "Message-ID: <brief@example.test>\r\nFrom: Pat <pat@example.test>\r\nTo: Rae <rae@example.test>\r\nSubject: Atlas brief\r\nDate: Wed, 4 Mar 2026 10:00:00 +0000\r\n\r\nRead the draft.\r\n";
    imap.put_of(&account.address, "INBOX", NOW as u64, raw, &[]);
    let mut session = Session::open_at(&Server::Plain(imap.address()), &account, Auth::Password(standin::PASSWORD.into())).unwrap();
    sync::sync_in(&mut session, &account, &store, None, &AtomicBool::new(false), &mut |_| {}).unwrap();
    session.close();
    let inbox = store.folders(&account.id()).into_iter().find(|f| f.name == "INBOX").unwrap();
    (store, account, inbox)
}
