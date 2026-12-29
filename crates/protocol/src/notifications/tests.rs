use super::*;

/// The bell's count is the look's own colour until a hue is chosen,
/// and settings from before it read as they were.
#[test]
fn the_bells_count_in_a_hue() {
    let s: NotificationSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(s.badge, None);
    assert!(!serde_json::to_string(&s).unwrap().contains("badge"), "nothing written while it's the look's own");
    let s: NotificationSettings = serde_json::from_str(r#"{"badge": "teal"}"#).unwrap();
    assert_eq!(s.badge, Some(olo_theme::Hue::Teal));
    let state = NotificationState { unread: 2, badge: s.badge, ..Default::default() };
    let back: NotificationState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(back.badge, Some(olo_theme::Hue::Teal));
    assert_eq!(serde_json::from_str::<NotificationState>(r#"{"unread": 1}"#).unwrap().badge, None);
}

#[test]
fn do_not_disturb() {
    let mut s = NotificationSettings::default();
    assert!(!s.quiet(1000, 600));
    s.dnd = true;
    assert!(s.quiet(1000, 600));
    s.dnd_until = Some(2000);
    assert!(s.quiet(1999, 600) && !s.quiet(2000, 600));
    s.dnd = false;
    // 22:00 to 07:00, across midnight.
    s.schedule = Some((22 * 60, 7 * 60));
    assert!(s.quiet(0, 23 * 60) && s.quiet(0, 60) && !s.quiet(0, 7 * 60) && !s.quiet(0, 12 * 60));
    // 13:00 to 14:00.
    s.schedule = Some((13 * 60, 14 * 60));
    assert!(s.quiet(0, 13 * 60 + 30) && !s.quiet(0, 14 * 60));
    // Quiet while sharing the screen unless asked not to, settings
    // from before it was a choice too.
    assert!(NotificationSettings::default().while_sharing);
    let old: NotificationSettings = serde_json::from_str(r#"{"dnd": false, "seconds": 6}"#).unwrap();
    assert!(old.while_sharing);
}

#[test]
fn apps_default_to_everything() {
    let mut s = NotificationSettings::default();
    assert_eq!(s.app("Mail"), AppNotifications::default());
    s.apps.insert("Mail".into(), AppNotifications { banners: false, sounds: false, history: false });
    assert!(s.app("Mail").blocked());
    let back: NotificationSettings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(back, s);
    // Older files, fewer fields.
    let partial: NotificationSettings = serde_json::from_str(r#"{"dnd": true}"#).unwrap();
    assert!(partial.dnd && partial.seconds == 6);
    assert!(partial.fade && partial.fade_minutes == 60, "fading on, over an hour, unless turned off");
}

#[test]
fn a_site_falls_back_to_its_browser() {
    let mut s = NotificationSettings::default();
    let quiet = AppNotifications { banners: false, sounds: false, history: true };
    s.apps.insert("Google Chrome".into(), quiet);
    assert_eq!(s.app_via("GitHub", Some("Google Chrome")), quiet);
    s.apps.insert("GitHub".into(), AppNotifications::default());
    assert_eq!(s.app_via("GitHub", Some("Google Chrome")), AppNotifications::default());
    assert_eq!(s.app_via("Mail", None), AppNotifications::default());
}

#[test]
fn fading() {
    let mut s = NotificationSettings { fade_minutes: 60, ..Default::default() };
    assert_eq!(s.strength(0), 1.0);
    // Slowly at first: still strong at a quarter of the way.
    assert!(s.strength(15 * 60) > 0.85);
    assert!(s.strength(30 * 60) < s.strength(15 * 60));
    assert_eq!(s.strength(3600), 0.0);
    assert!(!s.faded(3599) && s.faded(3600));
    s.fade = false;
    assert!(s.strength(100_000) == 1.0 && !s.faded(100_000));
}

#[test]
fn an_apps_notifications_drain_together() {
    let now = 10_000;
    // Two new, one pinned: full.
    let mut app = NoteApp { count: 3, fading: vec![now, now - 5], ..Default::default() };
    assert!(app.freshness(Some(60), now) > 0.9999);
    // One of the two as old as marks get: its third is at the floor,
    // and stays there (it's unread: it doesn't fade away).
    app.fading[1] = now - 3600;
    assert!((app.freshness(Some(60), now) - (2.0 + UNREAD_FLOOR) / 3.0).abs() < 1e-6);
    app.fading[1] = 0;
    assert!((app.freshness(Some(60), now) - (2.0 + UNREAD_FLOOR) / 3.0).abs() < 1e-6);
    // All of an app's as old as that: its dot at the floor, no lower.
    let old_app = NoteApp { count: 2, fading: vec![now - 9000, now - 9000], ..Default::default() };
    assert_eq!(old_app.freshness(Some(60), now), UNREAD_FLOOR);
    // A card's dot: draining for the hour, then at its floor, still.
    let card = InboxCard { time: now - 1800, fade_minutes: Some(60), ..Default::default() };
    assert!(card.draining(now) && card.strength(now) > UNREAD_FLOOR && card.strength(now) < 1.0);
    assert!(!card.draining(now + 7200) && card.strength(now + 7200) == UNREAD_FLOOR);
    assert!(!InboxCard { time: now - 1800, ..Default::default() }.draining(now), "one that doesn't fade isn't draining");
    // Halfway through its fade: part of its third.
    app.fading[1] = now - 1800;
    let half = app.freshness(Some(60), now);
    assert!(half > 2.0 / 3.0 && half < 1.0);
    // Fading off, or an older service that didn't count: full.
    assert_eq!(app.freshness(None, now), 1.0);
    assert_eq!(NoteApp::default().freshness(Some(60), now), 1.0);
    // An older service's state still reads.
    let old: NotificationState = serde_json::from_str(r#"{"unread":1,"quiet":false,"apps":[{"name":"Slack","newest":[5,1]}]}"#).unwrap();
    assert_eq!((old.apps[0].count, old.fade_minutes), (0, None));
}

#[test]
fn looks() {
    assert_eq!(parse_color("#25D366"), Some([0x25, 0xd3, 0x66]));
    assert_eq!(parse_color("f80"), Some([0xff, 0x88, 0x00]));
    assert_eq!(parse_color("#12345"), None);
    assert_eq!(NoteStyle::parse("chat"), Some(NoteStyle::Message));
    assert_eq!(CardSize::parse("wide"), Some(CardSize::Large));
    assert!(NoteLook::default().is_plain());
    let look = NoteLook { badge: Some("PR #42".into()), fields: vec![("Branch".into(), "main".into())], ..Default::default() };
    let back: NoteLook = serde_json::from_str(&serde_json::to_string(&look).unwrap()).unwrap();
    assert_eq!(back, look);
    // (Nothing of a file written where there is none: a note kept before them reads the same.)
    assert!(!serde_json::to_string(&look).unwrap().contains("file"));
}

/// A card of Deskbar's Inbox has its notification's picture where that drags out as a file (a
/// screenshot's; a recording's poster, handing on the video), both files as the notification came; a
/// picture only shown, or one whose own file isn't known, has none. A card written before there were
/// pictures reads as one without. And a file is "still" the one found only while its own entry is: not
/// another given its name since, not a link to it.
#[test]
fn a_cards_picture_is_what_its_banner_drags_out() {
    let id = FileId(1, 2, 3);
    let shot = NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), image_id: Some(id), image_size: Some((2560, 1600)), ..Default::default() };
    let picture = shot.card_picture().unwrap();
    assert_eq!((picture.image.as_str(), picture.file.as_str(), picture.size), ("/home/a/Pictures/screenshot4.png", "/home/a/Pictures/screenshot4.png", Some((2560, 1600))));
    let video = NoteLook {
        image: Some("/home/a/.cache/olo/screenshot/poster.png".into()),
        image_id: Some(FileId(1, 8, 0)),
        file: Some("/home/a/Videos/Screen Recording.mp4".into()),
        file_id: Some(FileId(1, 9, 0)),
        ..Default::default()
    };
    let picture = video.card_picture().unwrap();
    assert_eq!((picture.image_id, picture.file.as_str(), picture.file_id), (FileId(1, 8, 0), "/home/a/Videos/Screen Recording.mp4", FileId(1, 9, 0)));
    assert_eq!(NoteLook { shown_only: true, ..shot.clone() }.card_picture(), None);
    assert_eq!(NoteLook { image_id: None, ..video.clone() }.card_picture(), None, "its poster's file isn't known as it came");
    let card = InboxCard { id: 7, picture: shot.card_picture(), ..Default::default() };
    let back: InboxCard = serde_json::from_str(&serde_json::to_string(&card).unwrap()).unwrap();
    assert_eq!(back, card);
    let old: InboxCard = serde_json::from_str(r#"{"id":7,"app":"Screenshot","title":"t","detail":"","attention":false}"#).unwrap();
    assert_eq!(old.picture, None);

    let scratch = crate::test_dir::new("card-");
    let dir = scratch.path();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"one").unwrap();
    let id = FileId::of(&path).unwrap();
    assert!(id.still_at(&path));
    let link = dir.join("link.png");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(!id.still_at(&link), "a link to it isn't a file of its own");
    std::fs::rename(&path, dir.join("trashed.png")).unwrap();
    assert!(!id.still_at(&path), "gone");
    std::fs::write(&path, b"two").unwrap();
    assert!(!id.still_at(&path), "another file given its name");
}

/// What a notification's picture dragged out is: its file where it says one, else the picture's own;
/// only a picture or a video, by a whole path.
#[test]
fn what_a_picture_dragged_out_is() {
    let id = Some(FileId(1, 2, 3));
    let shot = NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), image_id: id, ..Default::default() };
    assert_eq!(shot.dragged(), Some(("/home/a/Pictures/screenshot4.png", FileId(1, 2, 3))));
    // A recording: its poster shown, its video dragged out.
    let video =
        NoteLook { image: Some("/home/a/.cache/olo/screenshot/poster.png".into()), file: Some("/home/a/Videos/Screen Recording.mp4".into()), file_id: Some(FileId(1, 9, 0)), ..Default::default() };
    assert_eq!(video.dragged(), Some(("/home/a/Videos/Screen Recording.mp4", FileId(1, 9, 0))));
    // Not a picture or a video, not a whole path, or no picture shown: nothing dragged.
    let key = NoteLook { image: Some("/home/a/p.png".into()), file: Some("/home/a/.ssh/id_ed25519".into()), file_id: id, ..Default::default() };
    assert_eq!(key.dragged(), None);
    assert_eq!(NoteLook { image: Some("p.png".into()), image_id: id, ..Default::default() }.dragged(), None);
    assert_eq!(NoteLook { file: Some("/home/a/v.mp4".into()), file_id: id, ..Default::default() }.dragged(), None);
    // Not known as it came (kept from before, or not there yet): nothing offered that would fail.
    assert_eq!(NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), ..Default::default() }.dragged(), None);
    assert_eq!(NoteLook { file_id: None, ..video.clone() }.dragged(), None);
    // Shown only (its sender couldn't vouch for its file): never handed on, nor its picture as itself.
    assert_eq!(NoteLook { shown_only: true, ..video.clone() }.dragged(), None);
    assert_eq!(NoteLook { shown_only: true, ..shot.clone() }.dragged(), None);
    assert!(!serde_json::to_string(&shot).unwrap().contains("shown_only"));
    assert!(shows_as_media(std::path::Path::new("/a/B.PNG")) && shows_as_media(std::path::Path::new("/a/r.webm")) && !shows_as_media(std::path::Path::new("/a/notes.txt")));
    // Kept and read back as it was; a note from before them, without.
    let back: NoteLook = serde_json::from_str(&serde_json::to_string(&video).unwrap()).unwrap();
    assert_eq!(back, video);
    assert!(serde_json::to_string(&video).unwrap().contains(r#""file_id":[1,9,0]"#));
    let old: NoteLook = serde_json::from_str(r#"{"image":"/a.png","image_size":[4,3]}"#).unwrap();
    assert_eq!((old.image_id, old.file, old.file_id), (None, None, None));
}

/// A file is known as itself: another given its name since is another.
#[test]
fn a_file_is_known_from_another_of_its_name() {
    let scratch = crate::test_dir::new("file-id-");
    let dir = scratch.path();
    let path = dir.join("screenshot1.png");
    std::fs::write(&path, b"one").unwrap();
    let was = FileId::of(&path);
    assert!(was.is_some() && FileId::of(&path) == was);
    // Moved away (to the Trash, say), and another made under its name.
    std::fs::rename(&path, dir.join("kept.png")).unwrap();
    assert_eq!(FileId::of(&path), None);
    std::fs::write(&path, b"two").unwrap();
    assert!(FileId::of(&path).is_some() && FileId::of(&path) != was);
    // The open file's is the file's, whatever has its name since.
    let open = std::fs::File::open(&path).unwrap();
    let now = FileId::of(&path);
    std::fs::rename(&path, dir.join("moved.png")).unwrap();
    std::fs::write(&path, b"three").unwrap();
    assert!(FileId::of_file(&open) == now && FileId::of(&path) != now);
}

/// A file's identity said and read back (what a saved file's actions carry); nothing else reads as one.
#[test]
fn a_file_id_is_said_and_read_back() {
    let id = FileId(66305, 1_234_567, 1_764_312_345_123_456_789);
    assert_eq!(id.to_string(), "66305-1234567-1764312345123456789");
    assert_eq!(FileId::parse(&id.to_string()), Some(id));
    for bad in ["", "1-2", "1-2-3-4", "1--3", "a-2-3", "1-2-3 ", "-1-2-3", "+1-2-3", "1-2-99999999999999999999", "--record"] {
        assert_eq!(FileId::parse(bad), None, "{bad:?}");
    }
}

/// Upgrade compatibility of `InboxCard::pinned` and `InboxCard::instance`
/// both ways: a new reader given a card without those fields reads it as
/// unpinned with `instance == 0` (so Deskbar knows the producer was not
/// pin-aware); an older reader (whose struct has neither field) ignores
/// both when present; and false/zero fields are omitted on the wire.
#[test]
fn inbox_card_pinned_upgrade_compat() {
    // New Deskbar reading a card an older olo-notifications wrote (no `pinned` or `instance`).
    let old_json = r#"{"id":7,"app":"Rex","title":"Done","detail":"All pass","attention":false,"time":100}"#;
    let card: InboxCard = serde_json::from_str(old_json).unwrap();
    assert_eq!((card.id, card.pinned, card.instance, card.fade_minutes), (7, false, 0, None));
    // Unpinned card with instance 0 omits both `pinned` and `instance` when serialized.
    let unpinned_json = serde_json::to_string(&card).unwrap();
    assert!(!unpinned_json.contains("pinned") && !unpinned_json.contains("instance"), "defaults should omit fields: {unpinned_json}");

    // Pin-aware card serializes `"pinned":true` and `"instance":42`, round-trips on the
    // new type, and is ignored without error by an older reader without those fields.
    let pinned_card = InboxCard { pinned: true, instance: 42, ..card.clone() };
    let pinned_json = serde_json::to_string(&pinned_card).unwrap();
    assert!(pinned_json.contains(r#""pinned":true"#) && pinned_json.contains(r#""instance":42"#), "{pinned_json}");
    assert_eq!(serde_json::from_str::<InboxCard>(&pinned_json).unwrap(), pinned_card);

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct OldInboxCard {
        id: u32,
        app: String,
        #[serde(default)]
        icons: Vec<String>,
        title: String,
        detail: String,
        attention: bool,
        #[serde(default)]
        time: u64,
        #[serde(default)]
        fade_minutes: Option<u32>,
    }
    let older: OldInboxCard = serde_json::from_str(&pinned_json).unwrap();
    assert_eq!((older.id, older.title.as_str(), older.attention), (7, "Done", false));

    // Inside NotificationState and Body::Inbox too.
    let state = NotificationState { unread: 1, cards: vec![pinned_card.clone()], ..Default::default() };
    let state_back: NotificationState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(state_back.cards, vec![pinned_card]);
}
