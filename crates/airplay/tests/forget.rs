//! Forgetting a receiver as Preferences does it: one of the list the
//! menus read (`olo_protocol::airplay::paired`), taken out of the file
//! by `olo_airplay::kept`. (One test: it sets this program's state
//! folder.)

use olo_airplay::kept;
use olo_protocol::airplay::{Speaks, paired};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[test]
fn the_one_in_the_menus_is_the_one_forgotten() {
    let dir = test_dir::new("olo-airplay-forget-");
    // SAFETY: this program's only test, before anything reads it.
    unsafe { std::env::set_var("XDG_STATE_HOME", dir.path()) };
    let file = kept::path();
    // None yet: nothing to forget, and nothing wrong.
    assert!(!kept::forget(Speaks::Cast, "", "Den").unwrap());

    // Two that an older Olo kept as they gave their names, one by its
    // name alone, among two others: each is forgotten, and no other.
    let line = |id: &str, name: &str, credentials: &str| serde_json::json!({ "device_id": id, "name": name, "credentials": credentials });
    let all = [line("01c4", "Den\u{1b}[2J", ""), line("", "Attic\u{7}", ""), line("02c4", "Den\u{1b}[2J", ""), line("", "Attic", "aa:bb:cc:dd")];
    std::fs::write(&file, serde_json::json!(all).to_string()).unwrap();
    for name in ["Den[2J", "Attic"] {
        let one = paired().into_iter().find(|p| p.speaks == Speaks::Cast && p.name == name).expect(name);
        assert!(kept::forget(one.speaks, &one.device_id, &one.name).unwrap(), "{name}");
    }
    let left: Vec<_> = paired().into_iter().map(|p| (p.device_id, p.name, p.speaks)).collect();
    assert_eq!(left, [("".into(), "Attic".into(), Speaks::AirPlay), ("02c4".into(), "Den[2J".into(), Speaks::Cast)]);

    // A list that can't be read: an error, and it's left as it is.
    std::fs::write(&file, "[{").unwrap();
    assert!(kept::forget(Speaks::Cast, "02c4", "Den").is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "[{");
}
