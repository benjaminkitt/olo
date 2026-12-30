use chrono::Local;
use olo_kit::{WindowOptions, clock, lint, review, words};
use olo_pool_ui::{
    aggregate::{Tab, demo_data},
    ui::{Of, PoolWindow, Told, WinMsg},
};
use olo_token_pool::{
    gateway::Shared,
    model::{Account, Provider},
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
fn a_narrow_german_day_summary_keeps_the_request_and_failure_counts() {
    let _lint = lint::Lint::new();
    words::set("de");
    let account = demo_data().pool.saved.accounts.into_iter().find(|a| a.id == "acc-x1").unwrap();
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
