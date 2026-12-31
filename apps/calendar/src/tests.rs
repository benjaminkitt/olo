use super::*;
use olo_calendar::store::{Item, Kept};
use olo_kit::{WindowHandle, lint};
use serde_json::json;

// Two people have the same collection and resource URLs.
fn shared() -> Book {
    let calendars = [("google:ada@example.org", "Ada"), ("google:bea@example.org", "Bea")].map(|(account, name)| {
        let mut kept = Kept { account: account.into(), name: "Team".into(), href: "https://example.org/team/".into(), writable: true, ..Default::default() };
        let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:review\nDTSTART:20261118T120000Z\nDTEND:20261118T130000Z\nSUMMARY:{name}\nBEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT10M\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n");
        kept.items.insert("https://example.org/team/review.ics".into(), Item { etag: "1".into(), ics });
        Arc::new(Cal::read(kept))
    });
    Book::new(calendars.into(), &["google:ada@example.org".into(), "google:bea@example.org".into()])
}

fn shown(book: &Book, choices: &Choices) -> Vec<Shown> {
    let day = jiff::civil::date(2026, 11, 18);
    book.shown(day, day.tomorrow().unwrap(), &TimeZone::UTC, &[], choices)
}

#[test]
fn shared_calendars_keep_separate_reminders_and_show_actions() {
    let book = shared();
    let now = jiff::civil::date(2026, 11, 18).at(10, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap();
    let choices = Choices::default();
    let list = service::reminders(&book, &choices, &[], &now, &TimeZone::UTC);
    let events = service::coming(&book, &choices, &[], &now, &TimeZone::UTC, true, &list).events;
    assert_eq!(events.iter().map(|e| e.reminds.len()).collect::<Vec<_>>(), [1, 1]);
    let accounts = events.iter().map(|e| to_reveal(&e.shows()).unwrap().2.unwrap()).collect::<Vec<_>>();
    assert_eq!(accounts, ["google:ada@example.org", "google:bea@example.org"]);
    assert_ne!(list[0].key, list[1].key);
}

#[test]
fn shared_calendars_keep_the_occurrence_selected_in_the_assistant() {
    let events = shown(&shared(), &Choices::default());
    let (_, index) = assistant::listing(&events, |_| "Team".to_owned());
    let answer = json!({"events": [1, 2], "changes": [{"kind": "delete", "event": 2}]});
    let (_, links, changes) = assistant::read(&answer, &index, &events, &[], true);
    assert_eq!(changes[0].title, "Bea");
    assert_eq!(links.len(), 2);
}

// The window starts with an empty private account list. Tests supply
// calendars in memory and hold all writes before any server is asked.
pub(crate) fn own_home() -> bool {
    home_in_language("en")
}

fn home_in_language(language: &str) -> bool {
    let mut home = None;
    lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = home.insert(tempfile::tempdir().unwrap()).path();
        child
            .env_clear()
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", home)
            .env("OLO_CALENDAR_ACCOUNTS", home.join("empty.json"))
            .env("OLO_LANGUAGE", language)
            .env("LC_ALL", "en_US.UTF-8")
            .env("TZ", "UTC");
        child.env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_none()
}

fn window(state: Option<String>) -> WindowHandle<Calendar> {
    window_at(1080.0, 720.0, state)
}

fn window_at(width: f32, height: f32, state: Option<String>) -> WindowHandle<Calendar> {
    let window = olo_kit::open_window(WindowOptions::new("Calendar", width, height), move |cx| Calendar::with_state(cx, state));
    lint::until_drawn(&window, "the private calendar list", |v, _| !v.loading);
    window
}

#[test]
fn the_window_draws_while_the_account_watch_waits() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let account = olo_calendar::account::watched().remove(0);
    let other = olo_kit::watch::watch([], |_| {}).unwrap();
    let mut initial = None;
    // Keep another watch busy looking up a path. The account watch
    // cannot register until the iterator returns its last entry.
    other.unwatched(std::iter::once_with(|| {
        let view = olo_kit::open_window(WindowOptions::new("Calendar", 1080.0, 720.0), |cx| Calendar::with_state(cx, None));
        let (paint, drawn) = std::sync::mpsc::channel();
        view.with(move |cx| {
            cx.flush_then(move |_| {
                let _ = paint.send(());
            })
        });
        initial = Some((view, drawn.recv_timeout(lint::DRAWN_GUARD)));
        &account
    }));
    let (view, drawn) = initial.unwrap();
    lint::until_drawn(&view, "the private account list after registration", |v, _| !v.loading);
    view.close();
    drawn.expect("the first frame waited for another file watch");
}

// Even a mistaken write cannot reach a server without a secret.
fn ada() -> Source {
    use olo_calendar::account::{Account, Provider};
    Source { account: Account { provider: Provider::Google, address: "ada@example.org".into(), server: String::new() }, secret: None }
}

fn on<R: Send + 'static>(window: &WindowHandle<Calendar>, f: impl FnOnce(&mut Calendar, &mut Cx<Calendar>) -> R + Send + 'static) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    window.update(move |v, cx| {
        v.book = Arc::new(shared());
        for c in &v.book.cals {
            v.standing.entry(c.kept.account.clone()).or_default().syncing = true;
        }
        let _ = tx.send(f(v, cx));
    });
    rx.recv_timeout(lint::DRAWN_GUARD).expect("the Calendar window did not answer")
}

#[test]
fn shared_calendars_hide_separately_even_with_an_old_visibility_setting() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    let visible = on(&view, |v, cx| {
        let titles = |v: &Calendar| {
            let settings: Settings = serde_json::from_str(&serde_json::to_string(&v.settings).unwrap()).unwrap();
            shown(&v.book, &settings.choices).into_iter().map(|s| s.title.to_string()).collect::<Vec<_>>()
        };
        v.message(Msg::Show(v.book.cals[0].id.clone(), false), cx);
        let first = titles(v);
        v.settings = serde_json::from_value(json!({"choices": {"hidden": ["https://example.org/team/"]}})).unwrap();
        let old = titles(v);
        v.message(Msg::Show(v.book.cals[1].id.clone(), true), cx);
        [first, old, titles(v)]
    });
    view.close();
    assert_eq!(visible, [vec!["Bea"], vec![], vec!["Bea"]]);
}

#[test]
fn shared_calendars_keep_the_editor_destination_after_reordering() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    let account = on(&view, |v, cx| {
        v.shown = Arc::new(shown(&v.book, &Choices::default()));
        let args = |account| olo_protocol::calendar::show_args(&v.shown[1].href, &v.shown[1].start.to_string(), account);
        let old = to_reveal(&args(None));
        let bea = to_reveal(&args(Some("google:bea@example.org")));
        v.reveal = old.clone();
        v.try_reveal();
        if v.selected.is_some() {
            return None;
        }
        let both = v.shown.clone();
        v.shown = Arc::new(vec![both[0].clone()]);
        v.reveal = old;
        v.try_reveal();
        if v.selected != Some(both[0].key()) {
            return None;
        }
        v.shown = both;
        v.reveal = bea;
        v.try_reveal();
        let opening = v.opening_of(v.selected.as_ref()?)?;
        let saving = editor::Saving { target: opening.target, draft: opening.draft, cal: opening.calendars[opening.calendar].0.clone() };
        Arc::make_mut(&mut v.book).cals.reverse();
        v.save_asked(saving, None, cx);
        v.writes.front().map(|w| w.account.clone())
    });
    view.close();
    assert_eq!(account.as_deref(), Some("google:bea@example.org"));
}

#[test]
fn calendar_proposals_translate_the_card_and_keep_the_event_data() {
    if !home_in_language("de") {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    on(&view, |v, cx| {
        v.message(Msg::Loaded(vec![ada()], v.book.cals.clone()), cx);
        let create = json!({"kind":"create", "start":"2026-11-18", "end":"2026-11-20", "all_day":true, "title":"Open", "location":"Save"});
        let (_, _, mut proposals) = assistant::read(&json!({"changes":[create]}), &[], &[], &[], true);
        let proposal = proposals.first_mut().unwrap();
        proposal.id = 101;
        proposal.state = assistant::State::Cancelled;
        v.settings.assistant = true;
        v.turns.push(assistant::Turn { question: "Review".into(), answer: "Draft".into(), proposals, ..Default::default() });
        cx.invalidate();
    });
    let nodes = lint::drawn(&view, |cx| cx.agent_nodes());
    for label in ["„Open“ hinzufügen", "Wo: Save", "Verworfen. Es wurde nichts geändert."] {
        assert!(nodes.iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == label)), "missing {label:?}");
    }
    assert!(nodes.iter().any(|n| n.name.as_ref().is_some_and(|s| s.starts_with("Wann: ") && s.contains("ganztägig"))));
    on(&view, |v, cx| {
        v.turns.clear();
        cx.invalidate();
    });
    let nodes = lint::drawn(&view, |cx| cx.agent_nodes());
    let labels: Vec<_> = nodes.iter().filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect();
    assert!(labels.iter().any(|s| s.contains("neue Termine und Änderungen vorschlagen")), "{labels:?}");
}

#[test]
fn a_pending_create_keeps_its_calendar_across_reload() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let earlier = json!({"cursor":"2026-11-18", "mode":"week", "turns":[["Earlier", "No changes", false]]});
    let view = window(Some(earlier.to_string()));
    let state = on(&view, |v, cx| {
        Arc::make_mut(&mut v.book).cals.remove(0);
        let create = json!({"kind":"create", "start":"2026-11-18T15:00", "end":"2026-11-18T15:30", "title":"Review", "location":"Office"});
        let (_, _, mut proposals) = assistant::read(&json!({"changes":[create.clone(), create.clone(), create]}), &[], &[], &[], true);
        v.place(&mut proposals);
        proposals[0].id = 101;
        proposals[1].id = 102;
        proposals[1].state = assistant::State::Cancelled;
        proposals[2].id = 103;
        proposals[2].state = assistant::State::Doing;
        v.turns.push(assistant::Turn { question: "Review".into(), answer: "Draft".into(), proposals, ..Default::default() });
        v.save_state(cx).unwrap()
    });
    view.close();
    let again = window(Some(state));
    let restored = on(&again, |v, cx| {
        if v.turns.first()?.answer != "No changes" || !v.turns[0].proposals.is_empty() || !v.writes.is_empty() {
            return None;
        }
        let p = v.turns.get(1)?.proposals.first()?.clone();
        let count = v.turns[1].proposals.len();
        let mut other = (*v.book).clone();
        other.cals.remove(1);
        let both = std::mem::replace(&mut v.book, Arc::new(other));
        let unavailable = v.proposed_new(&p, cx).is_none();
        v.book = both;
        v.approve(p.id, cx);
        v.settings = serde_json::from_str(&serde_json::to_string(&v.settings).unwrap()).unwrap();
        if v.new_destination()?.account != "google:bea@example.org" {
            return None;
        }
        Some((count, unavailable, p.location, v.writes.front()?.account.clone()))
    });
    again.close();
    assert_eq!(restored, Some((1, true, "Office".into(), "google:bea@example.org".into())));
}

#[test]
fn an_approved_create_rechecks_write_access_after_sync() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    let refused = on(&view, |v, cx| {
        let answer = json!({"changes":[{"kind":"create", "start":"2026-11-18T15:00", "end":"2026-11-18T15:30", "title":"Review"}]});
        let (_, _, mut proposals) = assistant::read(&answer, &[], &[], &[], true);
        v.place(&mut proposals);
        proposals[0].id = 101;
        v.turns.push(assistant::Turn { proposals, ..Default::default() });
        v.approve(101, cx);
        let id = v.writes.front()?.account.clone();
        let mut cal = (*v.book.cals[0]).clone();
        cal.kept.writable = false;
        v.sources.push(ada());
        v.message(Msg::Synced(id, Some(vec![Arc::new(cal)]), Ok(())), cx);
        v.sources.clear();
        Some((matches!(v.proposal(101)?.state, assistant::State::Failed(_)), v.writing, v.undo_top()))
    });
    view.close();
    assert_eq!(refused, Some((true, 0, None)));
}

#[test]
fn changing_language_updates_the_calendar_tab_and_the_empty_view_together() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    assert_eq!(lint::drawn(&view, |cx| cx.window_title().to_string()), "Calendar");
    view.update(|_, cx| {
        olo_kit::words::set("de");
        cx.invalidate();
    });
    lint::until_drawn(&view, "the German account button", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == "Konto hinzufügen …")));
    assert_eq!(lint::drawn(&view, |cx| cx.window_title().to_string()), "Kalender");
    view.close();
}

#[test]
fn the_agenda_heading_and_empty_list_use_the_start_date_in_context() {
    if !home_in_language("ru") {
        return;
    }
    let _lint = lint::Lint::new();
    let window = window(None);
    window.update(|v, cx| {
        v.sources.push(ada());
        v.settings.mode = Mode::Agenda;
        cx.invalidate();
    });
    let labels = || lint::drawn(&window, |cx| cx.agent_nodes().into_iter().filter(|n| n.role == "Label").filter_map(|n| n.name).collect::<Vec<_>>());
    for (day, name) in (1..=7).zip(["понедельник", "вторник", "среда", "четверг", "пятница", "суббота", "воскресенье"]) {
        window.update(move |v, cx| v.go(jiff::civil::date(2027, 2, day), cx));
        let date = format!("{day} февраля 2027 г. ({name})");
        let heading = format!("С {date}");
        let ending = format!("начиная с {date}.");
        let shown = labels();
        assert!(shown.iter().any(|s| s.as_str() == heading), "{shown:?}");
        assert!(shown.iter().any(|s| s.ends_with(&ending)), "{shown:?}");
    }
    window.update(|v, cx| {
        olo_kit::words::set("ja");
        v.go(jiff::civil::date(2026, 11, 18), cx);
    });
    let shown = labels();
    assert!(shown.iter().any(|s| s.as_str() == "2026年11月18日 水曜日から"), "{shown:?}");
    assert!(shown.iter().any(|s| s.as_str() == "2026年11月18日 水曜日から8週間は予定がありません。"), "{shown:?}");
    window.close();
}

#[test]
fn a_short_calendar_keeps_the_query_visible_beside_clear() {
    use olo_kit::{FontWeight, style};

    if !home_in_language("ru") {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(view::MIN_WIDTH, view::MIN_HEIGHT, None);
    on(&view, |v, cx| {
        v.message(Msg::Loaded(vec![ada()], v.book.cals.clone()), cx);
        v.search.update(cx, |field, cx| field.choose("Maple", cx));
    });
    lint::until_drawn(&view, "the empty search result", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|name| name.contains("Maple"))));
    lint::drawn(&view, |cx| {
        let nodes = cx.agent_nodes();
        let input = nodes.iter().find(|n| n.role == "TextInput" && n.value.as_ref().is_some_and(|s| s.as_str() == "Maple")).expect("the search query");
        let width = style::text_width("Maple", style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
        assert!(input.bounds.size.width >= width, "search has {:?} for {width:?} of text", input.bounds.size.width);
    });
    view.close();
}

#[test]
fn the_translated_preview_hint_fits_below_the_calendar_or_yields_at_minimum_size() {
    use olo_kit::{metrics, px, size};

    if !home_in_language("ru") {
        return;
    }
    let _lint = lint::Lint::new();
    let window = window_at(744., 720., None);
    for (width, height) in [(744., 720.), (512., 520.), (view::MIN_WIDTH, view::MIN_HEIGHT)] {
        lint::drawn(&window, move |cx| cx.resize_window(size(px(width), px(height))));
        lint::settle(&window);
        let (action, hint) = lint::drawn(&window, |cx| {
            let nodes = cx.agent_nodes();
            let bounds = |label| nodes.iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str() == label)).map(|n| n.bounds);
            let action = bounds(olo_kit::words::tr("Add an Account…")).expect("the empty calendar's action");
            (action, bounds(olo_kit::words::tr("Click an event to see it here; double-click it to change it.")))
        });
        let fits = |b: olo_kit::Bounds<olo_kit::Pixels>| b.left() >= px(metrics::WINDOW_INSET) && b.right() <= px(width - metrics::WINDOW_INSET) && b.bottom() <= px(height - metrics::WINDOW_INSET);
        assert!(fits(action), "{action:?} at {width} × {height}");
        if width == view::MIN_WIDTH {
            assert!(hint.is_none());
        } else {
            let hint = hint.expect("the preview explains how to open an event");
            assert!(fits(hint) && hint.top() > action.bottom(), "{hint:?} at {width} × {height}");
        }
    }
    window.close();
}

#[test]
fn search_and_view_tabs_follow_the_calendar_sources() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window(None);
    let check = |available| {
        let nodes = lint::drawn(&view, |cx| cx.agent_nodes());
        let enabled = |role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == name)).unwrap_or_else(|| panic!("missing {role} {name}")).enabled;
        if !available {
            assert!(enabled("Button", "Add an Account…"));
        }
        assert_eq!(enabled("TextInput", "Search"), available);
        for mode in Mode::ALL {
            assert_eq!(enabled("Tab", mode.name()), available);
        }
        assert_eq!(lint::drawn(&view, |cx| cx.command("mode:week")), available);
    };
    check(false);
    on(&view, |v, cx| v.message(Msg::Loaded(vec![ada()], v.book.cals.clone()), cx));
    check(true);
    on(&view, |v, cx| v.message(Msg::Loaded(vec![], vec![]), cx));
    check(false);
    view.close();
}

#[test]
fn a_double_click_near_the_foot_of_the_month_opens_the_same_event() {
    use olo_kit::MouseButton;
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(420.0, 720.0, Some(json!({"cursor":"2026-11-29","mode":"month"}).to_string()));
    on(&view, |v, cx| {
        v.sources.push(ada());
        let mut cal = v.book.cals[0].kept.clone();
        for event in cal.items.values_mut() {
            event.ics = event.ics.replace("20261118", "20261129");
        }
        v.book = Arc::new(Book::new(vec![Arc::new(Cal::read(cal))], &[]));
        v.changed(cx);
    });
    lint::until_drawn(&view, "the event in the last week", |v, _| v.shown.len() == 1);
    let at = lint::drawn(&view, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ListItem" && n.name.as_ref().is_some_and(|s| s.starts_with("Ada,"))).unwrap().bounds.center());
    // Present a frame after the first click before pressing the same spot again.
    for (down, clicks) in [(true, 1), (false, 1), (true, 2), (false, 2)] {
        lint::drawn(&view, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    let editor = lint::drawn(&view, |cx| cx.update_main_view(|v: &mut Calendar, _| v.editor.clone()).flatten());
    let opened = editor.as_ref().is_some_and(|editor| {
        lint::drawn(editor, |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_str() == "Title") && n.value.as_ref().is_some_and(|value| value.as_str() == "Ada")))
    });
    if let Some(editor) = editor {
        editor.close();
    }
    view.close();
    assert!(opened, "the second click missed Ada");
}

#[test]
fn a_day_chosen_across_a_month_boundary_stays_in_view() {
    use olo_kit::MouseButton;
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(1254.0, 226.0, Some(json!({"cursor":"2026-08-31","mode":"month"}).to_string()));
    on(&view, |v, cx| {
        v.sources.push(ada());
        v.settings.week_start = Some(6);
        cx.invalidate();
    });
    lint::drawn(&view, |cx| cx.update_main_view(|v: &mut Calendar, cx| v.month_scroll.scroll_to_bottom(cx)));
    lint::settle(&view);
    // September 1 is in the sixth row of August and the first row of September.
    for day in [jiff::civil::date(2026, 9, 1), jiff::civil::date(2026, 8, 31)] {
        let cell = || {
            let name = words::long_day(day);
            let nodes = lint::drawn(&view, |cx| cx.agent_nodes());
            let n = nodes.into_iter().find(|n| n.role == "Cell" && n.name.as_ref().is_some_and(|s| s.as_str() == name)).unwrap();
            let clip = n.clip.unwrap();
            assert!(n.bounds.top() >= clip.top() && n.bounds.bottom() <= clip.bottom(), "{n:?}");
            n
        };
        let at = cell().bounds.center();
        for down in [true, false] {
            lint::drawn(&view, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), 1)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        assert_eq!(cell().selected, Some(true));
    }
    view.close();
}

#[test]
fn the_small_month_stays_inside_the_sidebar_after_a_resize() {
    use olo_kit::{px, size};
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(860.0, 340.0, Some(json!({"cursor":"2026-11-18","mode":"month"}).to_string()));
    on(&view, |v, cx| {
        v.sources.push(ada());
        let cals = (0..16).map(|i| Arc::new(Cal::read(Kept { account: "google:ada@example.org".into(), href: format!("https://example.org/{i}/"), name: format!("Team {i}"), ..Default::default() })));
        v.book = Arc::new(Book::new(cals.collect(), &[]));
        cx.invalidate();
    });
    lint::drawn(&view, |cx| cx.update_main_view(|v: &mut Calendar, cx| v.calendars_scroll.scroll_to_bottom(cx)));
    lint::settle(&view);
    // The whole sidebar starts scrolling, then the weeks get shorter.
    let date = words::long_day(jiff::civil::date(2026, 11, 18));
    for height in [329., 328., 247., 246., 247., 232.] {
        lint::drawn(&view, move |cx| cx.resize_window(size(px(860.), px(height))));
        lint::settle(&view);
        let nodes = lint::drawn(&view, |cx| cx.agent_nodes());
        for (role, name) in [("Heading", "November 2026"), ("Button", date.as_str())] {
            let part = nodes.iter().find(|n| n.bounds.left() < px(crate::view::SIDEBAR) && n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == name));
            let part = part.unwrap_or_else(|| panic!("missing {name} at {height} pt"));
            let clip = part.clip.unwrap();
            let b = part.bounds;
            assert!(b.top() >= clip.top() && b.bottom() <= clip.bottom() && b.left() >= clip.left() + px(4.) && b.right() <= clip.right(), "{height} pt: {part:?}");
        }
    }
    view.close();
}

#[test]
fn sync_follows_the_wall_clock_after_sleep_and_a_backward_change() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let refreshed = [30, 960, -960].map(|seconds| {
        let view = window(None);
        let started = on(&view, move |v, cx| {
            v.sync_all(cx);
            let source = ada();
            let id = source.account.id();
            v.standing.remove(&id);
            v.sources.push(source);
            let at = jiff::Timestamp::from_second(jiff::Timestamp::now().as_second() + seconds).unwrap();
            v.woken(at, cx);
            v.standing.get(&id).is_some_and(|s| s.syncing)
        });
        view.close();
        started
    });
    assert_eq!(refreshed, [false, true, true]);
}

#[test]
fn a_month_event_keeps_its_right_margin_after_a_week_break() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(407.0, 753.0, Some(json!({"cursor":"2026-11-18","mode":"month"}).to_string()));
    on(&view, |v, cx| {
        v.sources.push(ada());
        v.settings.week_start = Some(6);
        let mut cal = v.book.cals[0].kept.clone();
        cal.items.values_mut().next().unwrap().ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:weekend\nDTSTART;VALUE=DATE:20261121\nDTEND;VALUE=DATE:20261123\nSUMMARY:Weekend on Texel\nEND:VEVENT\nEND:VCALENDAR\n".into();
        v.book = Arc::new(Book::new(vec![Arc::new(Cal::read(cal))], &[]));
        v.changed(cx);
    });
    lint::until_drawn(&view, "the weekend event", |v, _| v.shown.len() == 1);
    let (bars, lines) = lint::drawn(&view, |cx| {
        let bars = cx.agent_nodes().into_iter().filter(|n| n.role == "ListItem" && n.name.as_ref().is_some_and(|s| s.starts_with("Weekend on Texel,"))).map(|n| n.bounds).collect::<Vec<_>>();
        (bars, olo_kit::review::drawn_text(cx))
    });
    view.close();
    assert_eq!(bars.len(), 2, "one segment on Saturday and one on Sunday");
    for bar in bars {
        let title = lines.iter().find(|t| t.label.starts_with('W') && (t.middle - f32::from(bar.center().y)).abs() < 1.0).expect("visible event title");
        let gap = f32::from(bar.right()) - title.rect.right();
        assert!(gap >= 3.5, "only {gap} points after {}", title.label);
    }
}

#[test]
fn a_long_calendar_name_leaves_the_agenda_event_visible() {
    if !own_home() {
        return;
    }
    let _lint = lint::Lint::new();
    let view = window_at(520.0, 720.0, Some(json!({"cursor":"2026-11-18","mode":"agenda"}).to_string()));
    on(&view, |v, cx| {
        v.sources.push(ada());
        let mut cal = v.book.cals[0].kept.clone();
        cal.name = "Engineering ".repeat(12);
        v.book = Arc::new(Book::new(vec![Arc::new(Cal::read(cal))], &[]));
        v.changed(cx);
    });
    lint::until_drawn(&view, "the agenda event", |v, _| v.shown.len() == 1);
    let lines = lint::drawn(&view, olo_kit::review::drawn_text);
    view.close();
    let event = lines.iter().find(|t| t.label == "Ada").expect("the event title");
    let calendar = lines.iter().find(|t| t.label.starts_with("Engineering")).expect("the calendar name");
    assert!(event.rect.right() < calendar.rect.left());
}
