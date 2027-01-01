use chrono::Local;
use olo_kit::{WindowOptions, clock, lint, review, words};
use olo_pool_ui::{
    aggregate::{Tab, demo_data},
    ui::{Act, Of, PoolWindow, Told, WinMsg},
};
use olo_token_pool::{
    gateway::Shared,
    model::{Account, Outcome, Provider, Request, Usage, now},
    store::Saved,
    upstream::Upstreams,
};
use std::rc::Rc;

fn window_of(width: f32, height: f32, host: bool, accounts: Vec<Account>) -> olo_kit::WindowHandle<PoolWindow> {
    olo_kit::open_window(WindowOptions::new("Token Manager", width, height), move |cx| {
        let mut saved = Saved::default();
        saved.accounts = accounts;
        let shared = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let of = Of { host: host.then(|| "build".into()), act: Rc::new(|_| {}) };
        PoolWindow::new(shared, of, Told::default(), Tab::Accounts, cx)
    })
}

fn accounts(host: bool, updated: i64) -> olo_kit::WindowHandle<PoolWindow> {
    let mut account = Account::new("work".into(), "Workspace Dev".into(), Provider::Claude);
    account.email = Some("alex@work.example".into());
    account.synced = Some(updated);
    window_of(530., 357., host, vec![account])
}

fn codex_request(at: i64, outcome: Outcome) -> Request {
    Request { at, model: "gpt-5".into(), client: "Codex".into(), outcome, status: if outcome == Outcome::Failed { 502 } else { 200 }, ms: 120, usage: Usage { requests: 1, ..Usage::default() } }
}

#[test]
fn the_failure_count_rolls_over_with_the_accounts_day() {
    let _lint = lint::Lint::new();
    words::set("en");
    let day = Local::now().date_naive();
    let midnight = day.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(Local).earliest().unwrap().timestamp();
    let mut account = Account::new("work".into(), "Work".into(), Provider::Codex);
    for (at, outcome, booked, count, failed) in [
        (midnight - 1, Outcome::Failed, true, 0, false),
        (midnight, Outcome::Completed, true, 1, false),
        (midnight + 1, Outcome::Failed, false, 1, false),
        (midnight + 2, Outcome::Failed, true, 2, true),
    ] {
        let mut request = codex_request(at, outcome);
        if booked {
            account.record(&request.usage, &request.local_day(), at);
        } else {
            // A local rejection goes in Recent Requests without any usage.
            request.usage = Usage::default();
        }
        account.finished(request);
        let window = window_of(760., 480., false, vec![account.clone()]);
        let lines = lint::drawn(&window, review::drawn_text);
        window.close();
        let today = olo_kit::tr!("Today: {}", words::count(count, "1 request", "{n} requests"));
        assert!(lines.iter().any(|t| t.label.starts_with(&today)), "missing {today}");
        assert_eq!(lines.iter().any(|t| t.label.contains("failed")), failed, "{today}");
        if failed {
            assert!(lines.iter().any(|t| t.label == "1 failed"));
        }
    }
}

#[test]
fn the_account_menus_name_the_source_of_each_sign_in_in_the_selected_language() {
    let _lint = lint::Lint::new();
    words::set("de");
    for host in [false, true] {
        let window = accounts(host, 0);
        let at = olo_kit::Bounds::default();
        let labels = |message| {
            window.messenger().send(message);
            lint::drawn(&window, |cx| {
                let open = olo_kit::menu::open_menus(cx);
                olo_kit::menu::put_away(cx);
                open.into_iter()
                    .flat_map(|m| m.items)
                    .filter_map(|item| match item {
                        olo_kit::MenuItem::Action(a) => Some((a.command.to_string(), a.label.to_string())),
                        _ => None,
                    })
                    .collect::<std::collections::HashMap<_, _>>()
            })
        };
        let add = labels(WinMsg::AddMenu(at));
        let edit = labels(WinMsg::AccountMenu("work".into(), at));
        for (key, client) in [("import:claude", "Claude Code"), ("import:codex", "Codex")] {
            let expected = if host { olo_kit::tr!("Add {} Sign-In from {}", client, "build") } else { olo_kit::tr!("Add This Computer’s {} Sign-In", client) };
            assert_eq!(add[key], expected);
        }
        let expected = if host { olo_kit::tr!("Use {} Sign-In from {}", "Claude Code", "build") } else { olo_kit::tr!("Use This Computer’s {} Sign-In", "Claude Code") };
        assert_eq!(edit["sign-in"], expected);
        for (command, key) in [("reset", "Claim Banked Reset…"), ("sign-in-link", "Sign In Again with Link…")] {
            assert_ne!(words::tr(key), key);
            assert_eq!(edit[command], words::tr(key));
        }
        window.close();
    }
}

#[test]
fn signing_in_keeps_the_account_name_below_the_heading_in_a_horizontal_third() {
    let _lint = lint::Lint::new();
    words::set("fr");
    let mut accounts = demo_data().pool.saved.accounts;
    accounts.retain(|a| a.signed_out.is_none());
    // The middle of three stacked windows gets 254 points after the
    // default gaps on a 1280 × 800 screen. The decorator uses 31.
    let height = 254. - 31.;
    let options = olo_pool_ui::ui::window_options("Token Manager", "main");
    assert!(options.min_size.is_none_or(|(_, h)| h <= height), "the middle third cannot fit {:?}", options.min_size);
    let window = window_of(530., height, false, accounts);
    for (id, provider, account) in [("acc-c2", "Claude Code", "Home Pro"), ("acc-x1", "Codex", "Team Plus")] {
        let mut told = Told::default();
        told.signed_in(id, account, false);
        window.messenger().send(WinMsg::Told(told));
        lint::settle(&window);
        let lines = lint::drawn(&window, review::drawn_text);
        let heading = lines.iter().find(|t| t.label == provider).unwrap_or_else(|| panic!("missing {provider}: {lines:?}"));
        let name = lines.iter().find(|t| t.label == account).unwrap_or_else(|| panic!("the name scrolled away: {lines:?}"));
        assert!(name.rect.min.y > heading.rect.max.y, "the pinned heading covered the name");
    }
    window.close();
}

#[test]
fn the_first_account_keeps_its_email_above_the_two_row_footer() {
    let _lint = lint::Lint::new();
    words::set("en");
    let account = demo_data().pool.saved.accounts.into_iter().find(|a| a.id == "acc-c1").unwrap();
    let window = window_of(346., 357., false, vec![account]);
    let visible = || {
        lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes)
            .into_iter()
            .find(|n| !n.offscreen && n.name.as_deref().is_some_and(|s| s.starts_with("alex@work.example")))
            .expect("the account's address")
            .height
    };
    let full = visible();
    window.with(|cx| cx.resize_window(olo_kit::size(olo_kit::px(346.), olo_kit::px(223.))));
    lint::until_drawn(&window, "the shortest account list", |_, cx| cx.viewport_size().height == olo_kit::px(223.));
    let height = visible();
    assert!(height >= full - 0.5, "the list shows {height} of the address's {full} points");
    window.close();
}

#[test]
fn a_stopped_gateway_keeps_the_first_account_and_both_client_switches_in_reach() {
    use olo_pool_ui::ui::Stands;
    use olo_token_pool::clients::{Fault, Unread};

    let _lint = lint::Lint::new();
    let open = |width, height, unread: bool| {
        let window = olo_kit::open_window(WindowOptions::new("Token Manager", width, height), move |cx| {
            let shared = Shared::new(Default::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
            let mut pool = demo_data().pool;
            pool.open.clear();
            pool.error = Some("Could not bind 127.0.0.1:17892 (address already in use).".into());
            *shared.pool.lock().unwrap() = pool;
            let mut told = Told::default();
            told.service.stands = Stands::Running;
            told.clients = Some([true, true]);
            told.record = unread.then(|| Unread { path: "/example/state/client-settings.json".into(), fault: Fault::CutOff { line: 4, column: 1 } });
            PoolWindow::new(shared, Of { host: None, act: Rc::new(|_| {}) }, told, Tab::Accounts, cx)
        });
        window.with(|cx| cx.set_headless_scale(2.0));
        lint::until_drawn(&window, "the short tile at 2×", |_, cx| cx.scale_factor() == 2.0);
        let mut running = demo_data().running;
        running.daemon = None;
        window.messenger().send(WinMsg::FoundRunning(Box::new(running)));
        window
    };
    words::set("en");
    let record_title = "Token Manager can’t read its record of your clients’ settings";
    let whole_title = |window: &olo_kit::WindowHandle<PoolWindow>, title: &str| {
        use olo_kit::{FontWeight, style};

        let title = title.to_owned();
        lint::drawn(window, move |cx| {
            // Review keeps 28 characters of a label and the width of the entire painted line.
            let width = f32::from(style::text_width(title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD)));
            let lines = review::drawn_text(cx);
            lines.iter().any(|t| t.label.chars().eq(title.chars().take(28)) && (t.rect.width() - width).abs() < 0.001) && !cx.cut_texts().iter().any(|(_, text)| text.as_str() == title)
        })
    };
    let paired = [(912., 226., true), (1254., 226., true)];
    for (width, height, unread) in [(1254., 223., false), (346., 223., false), (530., 357., false), (346., 223., true)].into_iter().chain(paired) {
        let window = open(width, height, unread);
        for tab in [Tab::Accounts, Tab::Service] {
            window.messenger().send(WinMsg::Tab(tab));
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            let shown = |role: &str, label: &str| {
                nodes
                    .iter()
                    .find(|n| n.role == role && n.name.as_deref() == Some(label) && !n.offscreen && n.width > 0.0 && n.height >= 14.0 && n.y + n.height <= height && n.x + n.width <= width)
                    .unwrap_or_else(|| panic!("missing or clipped {label} at {width} × {height}, unread {unread}"))
            };
            for button in ["Change Port…", "Try Again"] {
                let action = shown("Button", button);
                assert!(action.enabled && action.clickable, "{button} must remain actionable");
            }
            let full = olo_kit::tr!("Another app is using port {}, so Claude\u{a0}Code and Codex can’t reach Token Manager.", 17892);
            let explanation = if unread && width == 346. { format!("Gateway stopped · {full}") } else { full };
            assert!(!shown("Label", &explanation).clickable, "the gateway explanation has no action");
            if unread {
                let aside = shown("Button", "Set Aside…");
                assert!(aside.clickable && aside.enabled);
                let record = nodes.iter().find(|n| n.role == "Label" && !n.offscreen && n.name.as_deref().is_some_and(|s| s.contains("client-settings.json"))).unwrap();
                assert!(!record.clickable && record.name.as_deref().unwrap().contains("is cut off at line 4 column 1"));
                if width == 346. {
                    let painted = lint::drawn(&window, review::drawn_text);
                    for (label, button) in [("Port 17892 · In use", "Try Again"), ("Settings file can’t be read.", "Set Aside…")] {
                        let action = painted.iter().find(|t| t.label == button).unwrap();
                        assert!(painted.iter().any(|t| t.label.starts_with(label) && t.baseline == action.baseline), "{label} does not line up with {button}");
                    }
                } else {
                    // The complete name in the tree can still end in an ellipsis on screen.
                    assert!(!shown("Label", record_title).clickable);
                    let title = if width == 912. { "Settings file can’t be read." } else { record_title };
                    assert!(whole_title(&window, title), "clipped record title at {width}");
                }
            }
            if tab == Tab::Accounts {
                let band = shown("Label", "Claude Code");
                let account = shown("CheckBox", "Work Max");
                assert!(account.height >= 19.5 && account.y >= band.y + band.height);
                for label in ["Add Account…", "Edit Account…", "Refresh Quota"] {
                    let button = shown("Button", label);
                    assert!(button.height >= 19.5 && button.y > account.y + account.height);
                }
            } else {
                let footer = shown("Button", "Turn Off").y.min(shown("Button", "Restart").y);
                for label in ["Claude Code", "Codex"] {
                    let toggle = shown("CheckBox", label);
                    assert!(toggle.height >= 19.5 && toggle.y + toggle.height < footer);
                }
                // The agent tree keeps the full count even if the second
                // switch forces the painted text to end at “1 ru…”.
                let lines = lint::drawn(&window, review::drawn_text);
                assert!(lines.iter().any(|t| t.label == "1 running" && t.baseline < footer), "clipped count at {width} × {height}");
                if let Some(header) = nodes.iter().find(|n| !n.offscreen && n.name.as_deref() == Some("Running Sessions")) {
                    assert!(header.y + header.height + 20.0 <= footer, "the footer covers the sessions list");
                }
            }
        }
        window.close();
    }

    words::set("de");
    // The German heading still needs its short form in the wider tile.
    let window = open(1254., 226., true);
    lint::settle(&window);
    let short = olo_kit::tr!("{} can’t be read.", words::tr("Settings file"));
    assert!(whole_title(&window, &short), "clipped German record title");
    window.close();
    let window = open(346., 223., false);
    lint::settle(&window);
    let nodes = lint::nodes(&window);
    let lines = lint::drawn(&window, review::drawn_text);
    window.close();
    for (short, full) in [("Add…", "Add Account…"), ("Edit…", "Edit Account…"), ("Refresh", "Refresh Quota")] {
        let label = words::tr(short);
        assert!(lines.iter().any(|t| t.label == label), "the button cut {label}");
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(label) && !n.offscreen).unwrap();
        assert_eq!(button.value.as_deref().and_then(|s| s.lines().next()), Some(words::tr(full)));
    }

    let window = open(1254., 223., false);
    for scale in [1., 1.5, 1.75, 2.] {
        window.with(move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the compact footer scale", move |_, cx| cx.scale_factor() == scale);
        lint::settle(&window);
        let lines = lint::drawn(&window, review::drawn_text);
        let edit = lines.iter().find(|t| t.label == words::tr("Edit Account…")).expect("full button");
        assert!(lines.iter().any(|t| t.label.starts_with("Aktualisiert ") && t.baseline == edit.baseline), "the update time at {scale}×");
    }
    window.close();
}

#[test]
fn an_unreachable_host_keeps_its_name_and_retry_inside_the_service_tab() {
    use olo_pool_ui::ui::Stands;

    let _lint = lint::Lint::new();
    for language in ["en", "de"] {
        words::set(language);
        let host = "Workshop build machine for quarterly reports";
        let window = olo_kit::open_window(WindowOptions::new("Token Manager", 346., 700.), move |cx| {
            let shared = Shared::new(Default::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
            let mut told = Told::default();
            told.service.stands = Stands::Unreachable;
            told.service.detail = Some("Connection timed out".into());
            PoolWindow::new(shared, Of { host: Some(host.into()), act: Rc::new(|_| {}) }, told, Tab::Service, cx)
        });
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        let lines = lint::drawn(&window, review::drawn_text);
        window.close();
        let retry = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(words::tr("Try Again")) && n.enabled && !n.offscreen).unwrap();
        assert!(lines.iter().any(|t| t.label == words::tr("Unreachable")), "the failure was cut off after the host name");
        for label in [olo_kit::tr!("Token Manager on {}", host), olo_kit::tr!("Can’t reach {}", host)] {
            let line = nodes.iter().find(|n| !n.offscreen && n.name.as_deref() == Some(label.as_str())).expect("agents retain the full host name");
            assert!(!line.clickable, "{label} has no action");
            assert!(line.x + line.width <= retry.x + retry.width + 1.0, "{label} crosses the panel’s right edge");
        }
    }
}

#[test]
fn a_dotted_account_name_keeps_digits_beside_sign_in_again() {
    let _lint = lint::Lint::new();
    words::set("en");
    let mut account = Account::new("office".into(), "192.168.100.100".into(), Provider::Claude);
    account.signed_out = Some("Sign in again.".into());
    let window = window_of(346., 357., false, vec![account]);
    let lines = lint::drawn(&window, review::drawn_text);
    let status = lines.iter().find(|t| t.label == "Signed out").expect("account status");
    assert!(lines.iter().any(|t| t.left < status.left && t.baseline == status.baseline && t.label.chars().any(|c| c.is_ascii_digit())), "{lines:?}");
    let mut told = Told::default();
    told.signed_in("office", "192.168.100.100.192.168.100.100.192.168.100.100", true);
    window.messenger().send(WinMsg::Told(told));
    let lines = lint::drawn(&window, review::drawn_text);
    let baseline = lines.iter().find(|t| t.label == "Refresh Quota").unwrap().baseline;
    assert!(lines.iter().any(|t| t.baseline == baseline && t.label.starts_with("192")), "the footer lost the name: {lines:?}");
    window.close();
}

#[test]
fn the_reset_question_keeps_the_account_and_expiration_in_the_selected_language() {
    let _lint = lint::Lint::new();
    words::set("de");
    for timed in [true, false] {
        let mut account = demo_data().pool.saved.accounts.into_iter().find(|a| a.id == "acc-c1").unwrap();
        if !timed {
            account.credits[0].expires_at = None;
        }
        let expected = match account.credit().unwrap().expires_at {
            Some(at) => olo_kit::tr!("Claim one of {}’s banked resets now (expires {})?", account.name, olo_pool_ui::clock(at)),
            None => olo_kit::tr!("Claim one of {}’s banked resets now?", account.name),
        };
        let window = window_of(790., 570., false, vec![account]);
        window.messenger().send(WinMsg::Account("acc-c1".into(), "reset".into()));
        let visible = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| !n.offscreen).filter_map(|n| n.name).collect::<Vec<_>>();
        let labels = visible();
        assert!(labels.contains(&expected), "missing {expected} in {labels:?}");
        for key in ["Claim Reset", "Cancel", "This refills the quota immediately and uses one banked reset."] {
            let label = words::tr(key);
            assert_ne!(label, key);
            assert!(labels.iter().any(|s| s == label), "missing {label}");
        }
        window.messenger().send(WinMsg::ResetCredit(None));
        assert!(!visible().contains(&expected));
        window.close();
    }
}

#[test]
fn an_open_reset_question_never_switches_to_a_different_credit() {
    use olo_token_pool::{host::View, model::ResetCredit};

    let _lint = lint::Lint::new();
    words::set("en");
    let mut account = Account::new("work".into(), "Work".into(), Provider::Codex);
    let grant = |id: &str, expires_at| ResetCredit { id: id.into(), remaining: 1, usable: true, expires_at, ..Default::default() };
    let first = now() + 3600;
    account.credits = vec![grant("", None), grant("later", Some(first + 3600)), grant("soon", Some(first))];
    let mut report = View { loaded: true, accounts: vec![account], ..View::default() };
    let host = Shared::new(Default::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
    host.show(&report);
    let shared = host.clone();
    let (send, claims) = std::sync::mpsc::channel();
    let window = olo_kit::open_window(WindowOptions::new("Token Manager", 790., 570.), move |cx| {
        let act = Rc::new(move |action| {
            if let Act::Redeem { id, credit } = action {
                send.send((id, credit)).unwrap();
            }
        });
        let mut told = Told::default();
        told.service.stands = olo_pool_ui::ui::Stands::Running;
        PoolWindow::new(shared, Of { host: Some("build".into()), act }, told, Tab::Accounts, cx)
    });
    let ask = || window.messenger().send(WinMsg::Account("work".into(), "reset".into()));
    let labels = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| !n.offscreen).filter_map(|n| n.name).collect::<Vec<_>>();
    ask();
    assert!(labels().contains(&olo_kit::tr!("Claim one of {}’s banked resets now (expires {})?", "Work", olo_pool_ui::clock(first))));

    // The next host report arrives while the question is open. The
    // expired grant is still in the list, beside two usable resets.
    report.accounts[0].credits[2].expires_at = Some(now());
    host.show(&report);
    window.messenger().send(WinMsg::Changed);
    let shown = labels();
    assert!(shown.iter().any(|s| s == "2 banked resets"), "{shown:?}");
    assert!(!shown.iter().any(|s| s == "Claim Reset"));
    for id in ["later", ""] {
        ask();
        let at = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str() == "Claim Reset")).unwrap().bounds.center());
        lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert_eq!(claims.recv_timeout(lint::DRAWN_GUARD).unwrap(), ("work".to_owned(), id.to_owned()));
        report.accounts[0].credits.retain(|c| c.id != id);
        host.show(&report);
        window.messenger().send(WinMsg::Changed);
    }
    assert!(!labels().iter().any(|s| s.contains("banked reset")));
    window.close();
}

#[test]
fn a_narrow_german_day_summary_keeps_the_request_and_failure_counts() {
    let _lint = lint::Lint::new();
    words::set("de");
    // Keep a two-digit request count even in the first minute of the day.
    let mut account = Account::new("work".into(), "Work".into(), Provider::Codex);
    let at = now();
    for i in 0..11 {
        let mut request = codex_request(at, if i == 10 { Outcome::Failed } else { Outcome::Completed });
        if request.outcome == Outcome::Completed {
            request.usage.input_tokens = 9_400;
            request.usage.output_tokens = 540;
        }
        account.record(&request.usage, &request.local_day(), at);
        account.finished(request);
    }
    let window = window_of(346., 530., false, vec![account]);
    let lines = lint::drawn(&window, review::drawn_text);
    let today = lines.iter().find(|t| t.label.starts_with("Heute: 11 Anfragen")).unwrap_or_else(|| panic!("the day summary was cut: {lines:?}"));
    assert!(lines.iter().any(|t| t.label.contains("1 fehlgeschlagen") && t.baseline == today.baseline), "{lines:?}");
    let nodes = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains("94k ein · 5k aus"))), "agents lost the token totals");
    window.close();
}

#[test]
fn provider_and_account_details_start_on_the_same_pixel() {
    let _lint = lint::Lint::new();
    words::set("fr");
    let account = demo_data().pool.saved.accounts.into_iter().find(|a| a.id == "acc-c1").unwrap();
    let window = window_of(530., 357., false, vec![account]);
    for scale in [1.25, 1.5, 1.75, 2.0, 1.0] {
        window.with(move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the Accounts scale", move |_, cx| cx.scale_factor() == scale);
        let lines = lint::drawn(&window, review::drawn_text);
        let line = |label: &str| lines.iter().find(|t| t.label.starts_with(label)).unwrap_or_else(|| panic!("missing {label}"));
        let x = |label: &str| (line(label).left * scale).round();
        let name = x("Work Max");
        assert_eq!((x("Claude Code"), x("alex@work.example")), (name, name), "at {scale}×");
        let y = ["alex@work.example", "5 heures", "Hebdomadaire", "Aujourd’hui"].map(|label| (line(label).baseline * scale).round());
        let gaps = y.windows(2).map(|pair| pair[1] - pair[0]);
        assert!(gaps.clone().fold(0.0, f32::max) - gaps.fold(f32::INFINITY, f32::min) <= 1.0, "uneven baselines at {scale}×: {y:?}");
    }
    window.close();
}

#[test]
fn a_short_accounts_window_shows_the_update_time_and_the_sign_in_result() {
    let _lint = lint::Lint::new();
    let mut missing = Vec::new();
    for language in &words::LANGUAGES {
        words::set(language.code);
        for h24 in [false, true] {
            clock::set_twenty_four_hour(h24);
            for host in [false, true] {
                let updated = Local::now().date_naive().and_hms_opt(23, 58, 0).unwrap().and_local_timezone(Local).earliest().unwrap().timestamp();
                let window = accounts(host, updated);
                let time = olo_kit::tr!("Updated {}", olo_pool_ui::clock_in(updated, h24));
                let idle = lint::drawn(&window, review::drawn_text);
                let mut told = Told::default();
                told.signed_in("work", "Workspace Dev", false);
                window.messenger().send(WinMsg::Told(told));
                // The agent tree keeps the whole note even if the footer paints none of it.
                let joined = lint::drawn(&window, review::drawn_text);
                window.close();
                let refresh = words::tr("Refresh Quota");
                let baseline = joined.iter().find(|t| t.label == refresh).expect("Refresh Quota").baseline;
                if !idle.iter().any(|t| t.label == time && t.baseline == baseline) {
                    missing.push((language.code, h24, host, time));
                }
                if !joined.iter().any(|t| t.label.starts_with("Work") && t.baseline == baseline) {
                    missing.push((language.code, h24, host, "Work…".into()));
                }
            }
        }
    }
    assert!(missing.is_empty(), "missing footer text (language, 24-hour, host, expected text): {missing:?}");
}
