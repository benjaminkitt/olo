use super::*;

#[test]
fn software_update_names_the_host_only_when_otalk_is_enabled() {
    for exe in ["otalk", "olo-otalk"] {
        let programs = ["olo-app-server".to_owned(), "olo-session".to_owned(), exe.to_owned()];
        assert_eq!(listing(&upgrade_names(&programs, true)), "the window server, the session and OTalk");
        assert_eq!(listing(&upgrade_names(&programs, false)), "the window server, the session and the app runtime");
    }
}

/// The window wakes when what it says of time next changes: each second
/// in the uptime's first hour, at the next minute in its first day, the
/// next hour after; sooner where "Checked … ago." changes first.
#[test]
fn it_wakes_when_its_words_change() {
    let s = |n: u64| Duration::from_secs(n);
    let ms = |n: u64| Duration::from_millis(n);
    assert_eq!(next_change(s(65) + ms(300), None), ms(700));
    assert_eq!(next_change(s(2 * 3600 + 30), None), s(30));
    assert_eq!(next_change(s(3 * 86400 + 600), None), s(3000));
    assert_eq!(next_change(s(3 * 86400 + 600), Some(s(5 * 60 + 15))), s(45));
    assert_eq!(next_change(s(3 * 86400 + 600), Some(s(2 * 3600 + 100))), s(3000));
    assert_eq!(next_change(s(3 * 86400), None), s(3600), "just changed: the next is a step away");
}

#[test]
fn uptime() {
    crate::test_language::in_language("en", || {
        assert_eq!(uptime_text(Duration::from_secs(65)), "1 minute, 5 seconds");
        assert_eq!(uptime_text(Duration::from_secs(3 * 3600 + 120)), "3 hours, 2 minutes");
        assert_eq!(uptime_text(Duration::from_secs(2 * 86400 + 3600 + 60)), "2 days, 1 hour");
        olo_kit::words::set("de");
        assert_eq!(uptime_text(Duration::from_secs(65)), "1 Minute, 5 Sekunden");
        assert_eq!(uptime_text(Duration::from_secs(2 * 86400 + 3600)), "2 Tage, 1 Stunde");
    });
    assert_eq!(installed_gb(32_367_952), 32);
    assert_eq!(installed_gb(15_900_000), 16);
    assert_eq!(apple_chip("apple,t6021").as_deref(), Some("Apple M2 Max"));
}

#[test]
fn listings_read_well() {
    let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(listing(&n(&["A"])), "A");
    assert_eq!(listing(&n(&["A", "B", "C"])), "A, B and C");
    assert_eq!(listing(&n(&["A", "B", "C", "D", "E", "F"])), "A, B, C and 3 others");
}

#[test]
fn older_release_detection_works_within_and_across_repositories() {
    let item = |tag: &str, version: &str, published: u64| olo_release::Listed { tag: tag.into(), title: tag.into(), version: version.into(), published, size: 100, summary: None };
    let official_installed =
        olo_release::Installed { version: Some("2026.12.09-aaaa".into()), committed: Some(2000), published: Some(2000), repo: Some(OFFICIAL_REPO.into()), at: Some(2000), sums: Vec::new() };
    let official_list = vec![item("v2", "2026.12.10-bbbb", 3000), item("v1", "2026.12.09-aaaa", 2000), item("v0", "2026.12.01-0000", 1000)];
    assert!(!is_older_than_installed(&official_list[0], &official_installed, &official_list, OFFICIAL_REPO));
    assert!(is_installed_release(&official_list[1], &official_installed, OFFICIAL_REPO));
    let unknown = olo_release::Installed { repo: None, ..official_installed.clone() };
    assert!(!is_installed_release(&official_list[1], &unknown, OFFICIAL_REPO));
    assert!(is_older_than_installed(&official_list[2], &official_installed, &official_list, OFFICIAL_REPO));

    // Switched to fork `dana/olo`: official version isn't in fork's list,
    // yet an older fork release still triggers the Go Back warning.
    let fork_list = vec![item("v-new", "2026.12.10-ffff", 2500), item("v-old", "2026.12.05-eeee", 1500)];
    assert!(!is_older_than_installed(&fork_list[0], &official_installed, &fork_list, "dana/olo"));
    assert!(is_older_than_installed(&fork_list[1], &official_installed, &fork_list, "dana/olo"));
    // Even if a fork reused the same version string, it is not marked installed from official.
    let same_ver = item("v1", "2026.12.09-aaaa", 2000);
    assert!(!is_installed_release(&same_ver, &official_installed, "dana/olo"));
}

#[test]
fn chooser_summary_is_omitted_when_same_as_offered_summary() {
    let mk = |tag: &str, version: &str, summary: Option<&str>| olo_release::Listed {
        tag: tag.into(),
        title: tag.into(),
        version: version.into(),
        published: 1000,
        size: 100,
        summary: summary.map(str::to_owned),
    };
    let offered = mk("v2026.12.10-dana", "2026.12.10-deadbeef", Some("Dana fork notes."));
    let other = mk("v2026.12.02-dana", "2026.12.02-cafe0001", Some("Older fork notes."));
    let none = mk("v2026.11.17", "2026.11.17-4e8d72a5", None);
    let shown = Some((Some("v2026.12.10-dana"), Some("2026.12.10-deadbeef")));

    assert_eq!(chooser_summary(&offered, shown), None, "do not repeat the offered summary under the chooser");
    assert_eq!(chooser_summary(&other, shown).as_deref(), Some("Older fork notes."));
    assert_eq!(chooser_summary(&none, shown), None);
    assert_eq!(chooser_summary(&offered, None).as_deref(), Some("Dana fork notes."), "show when no offer summary is above");
}
