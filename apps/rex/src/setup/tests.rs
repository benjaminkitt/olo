use super::*;

#[test]
fn an_earlier_setup_cannot_finish_or_add_a_replacement() {
    let mut slot = None;
    let first = inspect(&mut slot, demo("looking")).unwrap();
    let mut other = demo("looking").unwrap();
    other.name = "second".into();
    other.target = SshTarget::parse("ssh://alice@second.example").unwrap();
    let second = inspect(&mut slot, Some(other)).unwrap();
    assert!(complete(&mut slot, first.turn).is_none());
    assert!(first.stop.load(Ordering::Relaxed));
    assert!(matches!(slot.as_ref().unwrap().setup.stage, Stage::Looking));
    let saved = complete(&mut slot, second.turn).unwrap();
    assert_eq!(saved.host(), "second.example");
    assert!(complete(&mut slot, second.turn).is_none());

    let closed = inspect(&mut slot, demo("looking")).unwrap();
    slot.take().unwrap().cancel();
    assert!(complete(&mut slot, closed.turn).is_none());
}

#[test]
fn setup_accepts_go_only_while_asking_for_approval_or_a_key() {
    let mut slot = None;
    replace(&mut slot, demo("confirm").unwrap());
    let checking = slot.as_mut().unwrap().approve().unwrap();
    assert!(matches!(checking.setup.stage, Stage::Root { .. }));
    assert!(slot.as_mut().unwrap().approve().is_none());
    assert!(inspect(&mut slot, None).is_none());
    assert!(complete(&mut slot, checking.turn).is_none());

    slot.as_mut().unwrap().setup.stage = demo("key").unwrap().stage;
    let chosen = slot.as_mut().unwrap().approve().unwrap();
    assert!(chosen.setup.root_key.is_some());
    assert_ne!(chosen.turn, checking.turn);
    slot.as_mut().unwrap().setup.stage = demo("working").unwrap().stage;
    assert!(slot.as_mut().unwrap().approve().is_none());
    assert!(inspect(&mut slot, None).is_none());
    assert!(!chosen.stop.load(Ordering::Relaxed));

    replace(&mut slot, demo("failed").unwrap());
    assert!(chosen.stop.load(Ordering::Relaxed));
    assert!(complete(&mut slot, chosen.turn).is_none());
    let retry = inspect(&mut slot, None).unwrap();
    assert!(matches!(retry.setup.stage, Stage::Looking));
}

#[test]
fn an_ssh_address_names_an_account_that_isnt_root() {
    assert_eq!(address(""), Address::Empty);
    assert_eq!(address("   "), Address::Empty);
    assert_eq!(address("build.tailnet.ts.net"), Address::Other);
    assert_eq!(address("https://build.example.com:7297"), Address::Other);
    assert!(matches!(address("ssh://alice@build.example.com"), Address::Ssh(t) if t.user.as_deref() == Some("alice") && t.host == "build.example.com"));
    assert!(matches!(address(" ssh://alice@10.0.0.5:2222 "), Address::Ssh(t) if t.port == Some(2222)));
    assert!(matches!(address("ssh://build.example.com"), Address::Unfit(why) if why.contains("Name the account")));
    assert!(matches!(address("ssh://root@build.example.com"), Address::Unfit(why) if why.contains("your own account")));
    assert!(matches!(address("ssh://@build.example.com"), Address::Unfit(_)));
    assert!(matches!(address("ssh://"), Address::Unfit(_)));
}

#[test]
fn every_stage_can_be_pictured() {
    for named in ["looking", "confirm", "confirm-ends", "confirm-fedora", "unsupported", "root", "key", "nokeys", "working", "stopping", "failed", "failed-later", "refused"] {
        let setup = demo(named).unwrap_or_else(|| panic!("no demo of {named}"));
        assert_eq!((setup.host(), setup.root().as_str(), setup.root_by), ("build.example.com", "root@build.example.com", RootBy::Login));
        // (Each with root's work done through sudo, as the account.)
        let sudo = demo(&format!("{named}-sudo")).unwrap_or_else(|| panic!("no demo of {named}-sudo"));
        assert_eq!((sudo.account(), sudo.root_by, &sudo.stage), ("alice", RootBy::Sudo, &setup.stage));
    }
    assert!(matches!(demo("confirm").unwrap().stage, Stage::Confirm { steps, ends_sessions: false } if steps.len() == 5 && steps.iter().filter(|s| s.root).count() == 4));
    assert!(matches!(demo("confirm-ends").unwrap().stage, Stage::Confirm { ends_sessions: true, .. }));
    assert!(
        matches!(demo("refused").unwrap().stage, Stage::Failed { what, why, said, icon } if what == "build.example.com didn’t accept your keys for alice" && why.contains("~alice/.ssh/authorized_keys") && said.is_empty() && icon == "key")
    );
    assert_eq!(
        (after_couldnt("Install Rex’s package"), after_couldnt("Allow alice to sign in"), after_couldnt("")),
        ("install Rex’s package".to_owned(), "allow alice to sign in".to_owned(), String::new())
    );
    assert!(demo("nothing").is_none());
}
