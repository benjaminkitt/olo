//! How the touchpad's reports reach app_server (Activity ▸ Displays ▸
//! Touchpad, `Request::Frames`). Each latency runs from the kernel's
//! timestamp through libinput and Olo's touch filter to the main thread.
//! Activity asks for the last minute, including any wait for that thread.

use std::collections::VecDeque;

use olo_protocol::TouchHealth;

const SECOND_US: u64 = 1_000_000;
const WINDOW_US: u64 = 60 * SECOND_US;
const EXACT_PER_SECOND: usize = 2_048;
const GROUP_US: u64 = 1_000;

struct Report {
    at: u64,
    latency: u32,
    count: u32,
}

/// Keep the first 2,048 reports of each second individually. During
/// a burst, group the rest by millisecond. That limits each second to
/// 3,048 entries and keeps an early stall in the window for a full minute.
/// A group contributes its count at its worst latency, so percentiles
/// can run high for a burst. Its last report sets its age. Earlier
/// reports in the same group can stay up to 999 µs longer.
#[derive(Default)]
pub struct Track {
    reports: VecDeque<Report>,
    entries_this_second: usize,
}

impl Track {
    /// Both timestamps use libinput's monotonic clock.
    pub fn note(&mut self, now_us: u64, event_us: u64) {
        let latency = now_us.saturating_sub(event_us).min(u32::MAX as u64) as u32;
        while self.reports.front().is_some_and(|r| now_us.saturating_sub(r.at) > WINDOW_US) {
            self.reports.pop_front();
        }
        if let Some(last) = self.reports.back_mut()
            && last.at / SECOND_US == now_us / SECOND_US
        {
            // Start a separate group even if the last individual
            // report arrived in this same millisecond.
            if self.entries_this_second > EXACT_PER_SECOND && last.at / GROUP_US == now_us / GROUP_US {
                last.at = now_us;
                last.latency = last.latency.max(latency);
                last.count = last.count.saturating_add(1);
                return;
            }
        } else {
            self.entries_this_second = 0;
        }
        self.entries_this_second += 1;
        self.reports.push_back(Report { at: now_us, latency, count: 1 });
    }

    /// How many came in the last second, and the last minute's latencies.
    pub fn health(&self, now_us: u64) -> TouchHealth {
        let mut second = 0_u32;
        let mut total = 0_u64;
        let mut longest = 0;
        let mut minute = Vec::new();
        for r in self.reports.iter().rev() {
            let age = now_us.saturating_sub(r.at);
            if age > WINDOW_US {
                break;
            }
            if age < SECOND_US {
                second = second.saturating_add(r.count);
            }
            longest = longest.max(r.latency);
            total += u64::from(r.count);
            minute.push((r.latency, r.count));
        }
        TouchHealth {
            reports_second: second,
            reports_minute: total.min(u64::from(u32::MAX)) as u32,
            latency_p50_us: percentile(&mut minute, total, 50),
            latency_p99_us: percentile(&mut minute, total, 99),
            latency_max_us: u64::from(longest),
            ..Default::default()
        }
    }
}

/// Find the rank among reports without expanding a burst into copies
/// of its latency. Each partition leaves at most half the entries.
fn percentile(mut samples: &mut [(u32, u32)], total: u64, percent: u64) -> u64 {
    let mut rank = (total.saturating_sub(1) * percent + 50) / 100;
    if total > 0 && total == samples.len() as u64 {
        let (_, sample, _) = samples.select_nth_unstable_by_key(rank as usize, |s| s.0);
        return u64::from(sample.0);
    }
    while !samples.is_empty() {
        let middle = samples.len() / 2;
        let (before, sample, after) = samples.select_nth_unstable_by_key(middle, |s| s.0);
        let lower: u64 = before.iter().map(|s| u64::from(s.1)).sum();
        if rank < lower {
            samples = before;
        } else if rank < lower + u64::from(sample.1) {
            return u64::from(sample.0);
        } else {
            rank -= lower + u64::from(sample.1);
            samples = after;
        }
    }
    0
}

/// The calling thread's scheduling into `h`: app_server's main thread,
/// which reads the pad and runs the palm model (IPC is answered on it).
pub fn scheduling(h: &mut TouchHealth) {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() } as u32;
    h.nice = rustix::process::getpriority_process(None).unwrap_or(0);
    h.realtime = olo_system::priority::is_realtime(tid);
    h.util_min = olo_system::priority::util_min_of(tid).unwrap_or(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latencies_over_the_last_minute() {
        let mut t = Track::default();
        // A pad at 125 Hz for two minutes, each report 300 µs late but
        // every fiftieth 4 ms: the first minute's gone.
        let mut now = 1_000_000;
        for i in 0..15_000u64 {
            now += 8_000;
            let late = if i % 50 == 49 { 4_000 } else { 300 };
            t.note(now, now - late);
        }
        let h = t.health(now);
        assert_eq!(h.reports_second, 125);
        assert!((7_400..=7_600).contains(&h.reports_minute), "{}", h.reports_minute);
        assert_eq!((h.latency_p50_us, h.latency_max_us), (300, 4_000));
        assert_eq!(h.latency_p99_us, 4_000);
        // (An event stamped after it's handled, by another clock, is 0.)
        t.note(now + 8_000, now + 9_000);
        assert_eq!(t.health(now + 8_000).latency_p50_us, 300);
    }

    #[test]
    fn fast_touchpads_report_delays_for_the_entire_last_minute() {
        for rate in [300_u64, 1_000, 2_048] {
            let mut track = Track::default();
            // The slow start still belongs to the first reading.
            let start = 1_000_000;
            for i in 0..60 * rate {
                let now = start + i * 1_000_000 / rate;
                let delay = if i == 0 {
                    96_000
                } else if i < rate * 3 / 4 {
                    8_000
                } else {
                    100
                };
                track.note(now, now - delay);
            }
            let end = start + 59_999_999;
            let h = track.health(end);
            assert_eq!((h.reports_second, h.reports_minute), (rate as u32, (60 * rate) as u32));
            assert_eq!((h.latency_p50_us, h.latency_p99_us, h.latency_max_us), (100, 8_000, 96_000));
            // No further input. The first second ages out on its own.
            let h = track.health(end + 1_000_000);
            assert_eq!((h.reports_second, h.reports_minute), (0, (59 * rate) as u32));
            assert_eq!((h.latency_p50_us, h.latency_p99_us, h.latency_max_us), (100, 100, 100));
        }
    }

    #[test]
    fn a_touchpad_burst_keeps_its_count_and_peak_until_it_expires() {
        let mut track = Track::default();
        let start = 1_000_000;
        for i in 0..20_000 {
            let now = start + i * 40;
            let delay = if i < 5_000 { 100 } else { 8_000 };
            track.note(now, now - delay);
        }
        // Another short burst in the same second, with a slow report
        // followed by a fast one.
        track.note(start + 900_000, start + 900_000 - 96_000);
        track.note(start + 900_080, start + 900_080 - 100);
        let h = track.health(start + 900_100);
        assert_eq!((h.reports_second, h.reports_minute), (20_002, 20_002));
        assert_eq!((h.latency_p50_us, h.latency_p99_us, h.latency_max_us), (8_000, 8_000, 96_000));
        let last = track.health(start + 60_850_000);
        assert_eq!((last.reports_second, last.reports_minute, last.latency_max_us), (0, 2, 96_000));
        let quiet = track.health(start + 60_901_000);
        assert_eq!((quiet.reports_minute, quiet.latency_p99_us, quiet.latency_max_us), (0, 0, 0));
    }

    /// What noting a report costs: `cargo test --release -p app_server
    /// note_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn note_cost() {
        let mut t = Track::default();
        let n = 1_000_000u64;
        let start = std::time::Instant::now();
        for i in 0..n {
            t.note(i * 8_000 + crate::contacts::now_us() % 2, i * 8_000);
        }
        println!("{:.1} ns a report (with a clock read)", start.elapsed().as_nanos() as f64 / n as f64);
        let start = std::time::Instant::now();
        let h = std::hint::black_box(t.health(n * 8_000));
        println!("{:.0} µs for the minute's health ({} reports)", start.elapsed().as_secs_f64() * 1e6, h.reports_minute);
    }
}
