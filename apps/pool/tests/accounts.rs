use chrono::Local;
use olo_kit::{WindowOptions, clock, lint, review, words};
use olo_pool_ui::{
    aggregate::Tab,
    ui::{Of, PoolWindow, Told, WinMsg},
};
use olo_token_pool::{
    gateway::Shared,
    model::{Account, Provider},
    store::Saved,
    upstream::Upstreams,
};
use std::rc::Rc;

fn accounts(host: bool, updated: i64) -> olo_kit::WindowHandle<PoolWindow> {
    olo_kit::open_window(WindowOptions::new("Token Manager", 530., 357.), move |cx| {
        let mut account = Account::new("work".into(), "Workspace Dev".into(), Provider::Claude);
        account.email = Some("alex@work.example".into());
        account.synced = Some(updated);
        let mut saved = Saved::default();
        saved.accounts.push(account);
        let shared = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let of = Of { host: host.then(|| "build".into()), act: Rc::new(|_| {}) };
        PoolWindow::new(shared, of, Told::default(), Tab::Accounts, cx)
    })
}

#[test]
fn provider_and_account_details_start_on_the_same_pixel() {
    let _lint = lint::Lint::new();
    words::set("fr");
    let window = accounts(false, Local::now().timestamp());
    for scale in [1.25, 1.5, 1.75, 2.0, 1.0] {
        window.with(move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the Accounts scale", move |_, cx| cx.scale_factor() == scale);
        let lines = lint::drawn(&window, review::drawn_text);
        let x = |label: &str| (lines.iter().find(|t| t.label == label).unwrap_or_else(|| panic!("missing {label}")).left * scale).round();
        let name = x("Workspace Dev");
        assert_eq!((x("Claude Code"), x("alex@work.example")), (name, name), "at {scale}×");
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
