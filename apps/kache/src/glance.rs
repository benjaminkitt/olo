//! Kache's Deskbar widget (`olo_protocol::glance`; asked for with the app,
//! Ben, 2026-11-15: "a Deskbar widget of its own"). `olo-kache --glance`,
//! started by Deskbar, no window:
//!
//! - **Build Cache**: the day's hit rate (of what could be cached), the
//!   pool's slots in use; a note when kache is stopped or its store is
//!   over its limit; and the last 6 or 12 hours across, each its builds and
//!   the share of them that were hits (a bar). Its tip says the store too.
//!
//! Made from what Kache reads (`data::read`), again when kache's files
//! change, but at most every ten seconds (a burst of builds writes the
//! log many times a second), and as the hour turns (the hours move on).

use std::time::{Duration, Instant};

use olo_kit::{style, words::tr};
use olo_protocol::glance::{Body, Entry, Glance, Request, Slot, Timeline};

use crate::data;

/// The least time between two looks.
const EVERY: Duration = Duration::from_secs(10);

/// Serve Deskbar's Kache widgets until it asks for none.
pub fn serve() -> std::process::ExitCode {
    // The kit asks for paths before each update, including during
    // bursts of compiles. Read settings only when a new look is due.
    let next = std::cell::Cell::new(None::<Instant>);
    let wait = std::cell::Cell::new(None);
    let mut paths = Vec::new();
    let follow = || {
        let delay = next.get().and_then(|due| due.checked_duration_since(Instant::now()));
        wait.set(delay);
        if delay.is_none() {
            paths = data::watched_paths();
        }
        paths.clone()
    };
    olo_kit::glance::serve_following("kache", follow, |asked| {
        if let Some(delay) = wait.take() {
            return (Vec::new(), Some(delay));
        }
        next.set(Some(Instant::now() + EVERY));
        let snap = data::read();
        let now = (data::now_ms() / 1000) as i64;
        let made = asked.iter().map(|r| (r.widget, timeline(r, &snap, now))).collect();
        // (Again as the hour turns: the hours move on.)
        (made, Some(Duration::from_secs((3600 - now.rem_euclid(3600)) as u64 + 1)))
    })
}

/// Widget `r`'s timeline: one entry, from this minute.
pub fn timeline(r: &Request, snap: &data::Snapshot, now: i64) -> Timeline {
    let kind = olo_protocol::glance::kind("kache", &r.kind);
    let span: usize = kind.map_or("6", |k| k.value(&r.options, "span")).parse().unwrap_or(6);
    Timeline { entries: vec![Entry { from: now - now.rem_euclid(60), glance: glance(snap, span) }], made: now }
}

/// What it shows.
pub fn glance(snap: &data::Snapshot, span: usize) -> Glance {
    let running = snap.unit.as_ref().map(|u| u.running());
    let day = &snap.day;
    let rate = day.rate();
    let value = match (running, rate) {
        (Some(false), _) => tr("off").to_owned(),
        (_, Some(r)) => style::percent((r * 100.0).round(), 0),
        (_, None) => "—".to_owned(),
    };
    let mut detail = Vec::new();
    if let Some(p) = &snap.pool {
        detail.push(olo_kit::tr!("{} of {} slots", style::integer(p.compiles + p.tests), style::integer(p.size)));
    }
    let over = snap.daemon.as_ref().is_some_and(|d| data::sweep_due(data::budgeted(d.disk, snap.held_now, snap.counts_held), d.limit));
    let note = match running {
        Some(false) => Some(olo_kit::words::tr("kache is stopped: builds go on uncached").to_owned()),
        _ if over => snap.daemon.as_ref().map(|d| olo_kit::tr!("The store is over its {} limit", data::bytes(d.limit))),
        _ => None,
    };
    // The last hours, oldest first: each its builds and its share of hits.
    let n = span.clamp(1, day.hours.len().max(1));
    let first = day.hours.len().saturating_sub(n);
    let slots: Vec<Slot> = day.hours[first..]
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let at = day.from_ms + ((first + i) as u64) * 3_600_000;
            let label = crate::hour(at);
            let cacheable = h[0] + h[1];
            Slot { label, icon: None, value: style_count(h.iter().sum()), level: (cacheable > 0).then(|| h[0] as f32 / cacheable as f32) }
        })
        .collect();
    let mut tip = Vec::new();
    if running != Some(false) {
        tip.push(if rate.is_some() {
            olo_kit::tr!("Kache: {} of cacheable compilations were hits in the last 24 hours", value)
        } else {
            tr("Kache had no compilations to cache in the last 24 hours").to_owned()
        });
    }
    tip.extend(note.iter().cloned());
    tip.extend(detail.iter().cloned());
    if let Some(d) = &snap.daemon {
        tip.push(olo_kit::tr!("{} in its store", data::bytes(d.size)));
    }
    Glance {
        icon: Some("kache".into()),
        value,
        title: "Kache".into(),
        detail: detail.join(" · "),
        note,
        body: (!slots.is_empty()).then_some(Body::Slots { slots, hue: Some(olo_theme::Hue::Green) }),
        tip: tip.join(" · "),
        ..Glance::default()
    }
}

/// A count, short: "840", "1.2k".
fn style_count(n: u32) -> String {
    if n >= 1000 { olo_kit::tr!("{}k", style::decimal(f64::from(n) / 1000.0)) } else { n.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_clock_build_and_widget_agree_after_a_switch() {
        crate::test_language::in_language("ja", || {
            let mut snapshot = data::Snapshot::default();
            snapshot.day.from_ms = 15 * 3_600_000;
            snapshot.day.hours.push([1, 0, 0, 0]);
            snapshot.recent.push(data::Event { at_ms: snapshot.day.from_ms + 21_000, ..Default::default() });
            for (h24, time, tick) in [(true, "15:00:21", "15"), (false, "午後3:00:21", "午後3時")] {
                olo_kit::clock::set_twenty_four_hour(h24);
                let Some(Body::Slots { slots, .. }) = glance(&snapshot, 1).body else { panic!() };
                let rows = crate::Kache::rows(&snapshot.recent);
                assert_eq!((&*rows[0][0], &*slots[0].label), (time, tick));
            }
        });
    }

    #[test]
    fn french_widget_uses_the_same_rate_and_store_size_in_its_tip() {
        crate::test_language::in_language("fr", || {
            let mut snap = data::made_up(1_794_800_000_000);
            snap.day.hits = 900;
            snap.day.misses = 300;
            snap.day.hours = vec![[900, 300, 0, 0]];
            let g = glance(&snap, 1);
            assert_eq!(g.value, "75\u{a0}%");
            assert!(g.tip.contains(&g.value) && g.tip.contains("24 heures") && g.tip.contains("88,0 Go"), "{}", g.tip);
            let Some(Body::Slots { slots, .. }) = g.body else { panic!() };
            assert_eq!(slots[0].value, "1,2\u{a0}k");
            snap.day.hits = 8_400_000 * 12;
            snap.day.misses = 2_800_000 * 12;
            snap.day.hours = vec![[8_400_000, 2_800_000, 0, 0]; 12];
            let request = Request { widget: 1, kind: "status".into(), options: [("span".into(), "12".into())].into(), size: Default::default() };
            let hours = timeline(&request, &snap, 1_794_800_000);
            let Some(Body::Slots { slots, .. }) = &hours.entries[0].glance.body else { panic!() };
            assert_eq!(slots.len(), 12);
            assert!(slots.iter().all(|s| s.value == "11\u{202f}200,0\u{a0}k" && s.level == Some(0.75)), "{slots:?}");
            snap.unit.as_mut().unwrap().active = "inactive".into();
            let stopped = glance(&snap, 1);
            assert_eq!(stopped.value, "désactivé");
            assert!(stopped.tip.contains("arrêté") && !stopped.tip.contains("stopped"), "{}", stopped.tip);
        });
    }

    #[test]
    fn what_the_widget_says() {
        let snap = data::made_up(1_794_800_000_000);
        let g = glance(&snap, 6);
        assert_eq!(g.value, format!("{}%", (snap.day.rate().unwrap() * 100.0).round()));
        assert_eq!(g.detail, "9 of 16 slots");
        assert!(g.tip.contains("88.0 GB in its store"), "{}", g.tip);
        assert!(g.note.is_none(), "under its limit, running");
        let Some(Body::Slots { slots, .. }) = &g.body else { panic!("{:?}", g.body) };
        assert_eq!(slots.len(), 6);
        assert!(slots.iter().all(|s| s.level.is_some_and(|l| (0.0..=1.0).contains(&l))));
        assert!(g.tip.starts_with("Kache: ") && g.tip.contains("9 of 16 slots"), "{}", g.tip);
        let mut stopped = snap.clone();
        if let Some(u) = stopped.unit.as_mut() {
            u.active = "inactive".into();
            u.sub = "dead".into();
        }
        let g = glance(&stopped, 12);
        assert_eq!(g.value, "off");
        assert!(g.note.as_deref().is_some_and(|n| n.contains("stopped")));
        let Some(Body::Slots { slots, .. }) = &g.body else { panic!() };
        assert_eq!(slots.len(), 12);
        // The tip describes all entries. The limit counts shared bytes
        // only once and can exclude files still held by builds.
        const GB: u64 = 1_000_000_000;
        let mut store = snap.clone();
        let d = store.daemon.as_mut().unwrap();
        d.size = 486 * GB;
        d.disk = 418 * GB;
        d.limit = 322 * GB;
        store.held_now = Some(118 * GB);
        let g = glance(&store, 6);
        assert!(g.note.is_none() && g.tip.contains("486 GB in its store"), "{g:?}");
        store.counts_held = true;
        assert!(glance(&store, 6).note.is_some_and(|n| n.contains("over its 322 GB limit")));
        store.counts_held = false;
        store.held_now = None;
        assert!(glance(&store, 6).note.is_some());
        store.daemon.as_mut().unwrap().disk = 340 * GB;
        assert!(glance(&store, 6).note.is_none(), "within the 10% margin");
        store.daemon.as_mut().unwrap().disk = 355 * GB;
        assert!(glance(&store, 6).note.is_some());
        assert_eq!((style_count(840), style_count(1234)), ("840".to_owned(), "1.2k".to_owned()));
    }
}
