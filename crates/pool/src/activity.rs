//! The pool's activity over time: each minute's requests by client (with
//! their tokens and how many failed), kept for a day for the chart in the
//! Activity tab and `olo-pool --status --json`. The first direct request
//! of the day for each client and reason adds a notice without changing
//! those counts. Activity contains no credentials or request bodies. It
//! is kept apart from the sealed accounts, in a plain file of its own
//! (`state_dir()/pool-activity.json`). The worker saves changes once a
//! minute and before a handover or service stop. If the write fails,
//! the worker logs a warning and lets the handover or stop proceed.

use std::{collections::VecDeque, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Outcome, Provider, Request};

/// How long it is kept.
pub const KEEP_MINUTES: i64 = 24 * 60;

/// A client's requests in one minute.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Minute {
    /// Minutes since the epoch.
    pub minute: i64,
    pub client: String,
    pub requests: u32,
    /// Of them, those that didn't complete (rate limited, failed).
    #[serde(default)]
    pub failed: u32,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

/// Why the client used its own sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direct {
    Off,
    Paused,
    Empty,
    Elsewhere,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectUse {
    pub at: i64,
    pub provider: Provider,
    pub reason: Direct,
    /// The computers keeping the provider's sign-ins at the time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keepers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Activity {
    /// Oldest first.
    pub minutes: VecDeque<Minute>,
    #[serde(default)]
    pub direct: Vec<DirectUse>,
    /// Changed since it was last written.
    #[serde(skip)]
    pub dirty: bool,
}

/// What a client's requests came to over a stretch.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub failed: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Totals {
    fn include(&mut self, minute: &Minute) {
        self.requests += u64::from(minute.requests);
        self.failed += u64::from(minute.failed);
        self.input_tokens += minute.input_tokens;
        self.output_tokens += minute.output_tokens;
    }
}

pub fn path() -> PathBuf {
    olo_xdg::state_dir().join("pool-activity.json")
}

/// Whether a client's minutes are of one the pool no longer serves
/// (Antigravity's, as an older build named them): kept — they are what was
/// written — but never shown, counted or graphed.
pub fn hidden(client: &str) -> bool {
    client.eq_ignore_ascii_case("Antigravity") || client.eq_ignore_ascii_case("agy")
}

impl Activity {
    /// Keep the first notice for the local day, even if a request
    /// arrived while the activity file was still loading.
    pub(crate) fn note_direct(&mut self, notice: DirectUse) -> bool {
        let day = |at| chrono::DateTime::from_timestamp(at, 0).map(|t| t.with_timezone(&chrono::Local).date_naive());
        if self.direct.iter().any(|d| d.provider == notice.provider && d.reason == notice.reason && day(d.at) == day(notice.at)) {
            return false;
        }
        let at = self.direct.partition_point(|d| d.at <= notice.at);
        self.direct.insert(at, notice);
        self.dirty = true;
        true
    }

    // A turn can finish before the initial activity read. It may
    // belong to a minute already in the file.
    pub(crate) fn merge_minutes(&mut self, minutes: VecDeque<Minute>) {
        for row in minutes {
            match self.position(row.minute, &row.client) {
                Ok(i) => {
                    let m = &mut self.minutes[i];
                    m.requests = m.requests.saturating_add(row.requests);
                    m.failed = m.failed.saturating_add(row.failed);
                    m.input_tokens = m.input_tokens.saturating_add(row.input_tokens);
                    m.output_tokens = m.output_tokens.saturating_add(row.output_tokens);
                }
                Err(at) => self.minutes.insert(at, row),
            }
        }
    }

    // The existing row or where a new one belongs.
    fn position(&self, minute: i64, client: &str) -> Result<usize, usize> {
        let at = self.minutes.partition_point(|m| m.minute <= minute);
        self.minutes.range(..at).rev().take_while(|m| m.minute == minute).position(|m| m.client == client).map(|k| at - 1 - k).ok_or(at)
    }

    /// Count request `r` in its minute.
    pub fn record(&mut self, r: &Request) {
        let minute = r.at.div_euclid(60);
        let client = if r.client.is_empty() { "Other" } else { r.client.as_str() };
        let i = self.position(minute, client).unwrap_or_else(|at| {
            self.minutes.insert(at, Minute { minute, client: client.to_owned(), ..Default::default() });
            at
        });
        let m = &mut self.minutes[i];
        m.requests += 1;
        if matches!(r.outcome, Outcome::RateLimited | Outcome::Failed) {
            m.failed += 1;
        }
        m.input_tokens += r.usage.input_tokens;
        m.output_tokens += r.usage.output_tokens;
        self.prune(r.at);
        self.dirty = true;
    }

    /// Forget what is older than a day before `now` (seconds).
    pub fn prune(&mut self, now: i64) {
        let oldest = now.div_euclid(60) - KEEP_MINUTES;
        self.direct.retain(|d| d.at.div_euclid(60) > oldest);
        while self.minutes.front().is_some_and(|m| m.minute <= oldest) {
            self.minutes.pop_front();
        }
    }

    /// The clients seen, Claude Code and Codex first (Antigravity's past
    /// minutes are kept — they're what an older build wrote — but it is no
    /// longer one of the pool's, so it isn't shown).
    pub fn clients(&self) -> Vec<String> {
        let mut out: Vec<String> = ["Claude Code", "Codex"].map(String::from).to_vec();
        for m in &self.minutes {
            if !out.contains(&m.client) && !hidden(&m.client) {
                out.push(m.client.clone());
            }
        }
        out
    }

    /// `client`'s requests in each `bucket` minutes of the `span` minutes
    /// up to `now` (seconds), as a stepped line for a graph: each stretch
    /// from its start to its end at its count (per minute, so a span's
    /// stretches of any length read the same), oldest first.
    pub fn series(&self, client: &str, now: i64, span: i64, bucket: i64) -> VecDeque<(f64, f64)> {
        self.series_with_totals(client, now, span, bucket).0
    }

    /// The plotted rates and their legend count the same minutes, ending
    /// with the current minute even if another computer's clock is ahead.
    pub fn series_with_totals(&self, client: &str, now: i64, span: i64, bucket: i64) -> (VecDeque<(f64, f64)>, Totals) {
        let bucket = bucket.max(1);
        let end = now.div_euclid(60) + 1;
        let n = (span / bucket).max(1);
        let start = end - n * bucket;
        let mut counts = vec![0u32; n as usize];
        let mut totals = Totals::default();
        for m in self.minutes.iter().filter(|m| m.client == client && m.minute >= start && m.minute < end) {
            counts[((m.minute - start) / bucket) as usize] += m.requests;
            totals.include(m);
        }
        let mut out = VecDeque::with_capacity(counts.len() * 2);
        for (k, count) in counts.into_iter().enumerate() {
            let from = (start + k as i64 * bucket) * 60;
            let rate = count as f64 / bucket as f64;
            out.push_back((from as f64, rate));
            out.push_back(((from + bucket * 60) as f64 - 0.001, rate));
        }
        (out, totals)
    }

    /// `client`'s totals since `since` (seconds).
    pub fn totals(&self, client: &str, since: i64) -> Totals {
        let first = since.div_euclid(60);
        let mut totals = Totals::default();
        for m in self.minutes.iter().filter(|m| m.client == client && m.minute >= first) {
            totals.include(m);
        }
        totals
    }

    /// What was kept, if there is any.
    pub fn load() -> Activity {
        Self::load_from(&path())
    }

    pub(crate) fn load_from(path: &std::path::Path) -> Activity {
        let mut a: Activity = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        a.prune(crate::model::now());
        a.minutes.make_contiguous().sort_by_key(|m| m.minute);
        a
    }

    /// Keep it (if changed): a new file put in place of the old.
    pub fn save(&mut self) -> std::io::Result<()> {
        self.save_to(&path())
    }

    pub(crate) fn save_to(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Usage;

    fn request(at: i64, client: &str, outcome: Outcome) -> Request {
        Request { at, model: "m".into(), client: client.into(), outcome, status: 200, ms: 1, usage: Usage { requests: 1, input_tokens: 10, output_tokens: 2 } }
    }

    #[test]
    fn the_legend_counts_only_the_minutes_drawn() {
        let noon = 12 * 3600;
        let now = noon + 45;
        for (span, bucket) in [(60, 1), (360, 5), (1440, 15)] {
            // At 12:00:45, Last Hour starts at 11:01. A lone 11:00:05
            // request used to appear in the legend above an empty graph.
            let first = noon - (span - 1) * 60;
            let mut a = Activity::default();
            a.record(&request(first - 55, "Codex", Outcome::Failed));
            let (empty, totals) = a.series_with_totals("Codex", now, span, bucket);
            assert!(empty.iter().all(|&(_, rate)| rate == 0.0));
            assert_eq!(totals, Totals::default());

            // A minute from a host whose clock is ahead, then late arrivals.
            a.record(&request(noon + 60, "Codex", Outcome::Failed));
            a.record(&request(first, "Codex", Outcome::RateLimited));
            a.record(&request(noon, "Claude Code", Outcome::Completed));
            a.record(&request(now, "Codex", Outcome::Completed));
            let (line, totals) = a.series_with_totals("Codex", now, span, bucket);
            let rate = 1.0 / bucket as f64;
            assert_eq!(line.front(), Some(&(first as f64, rate)));
            assert_eq!(line.back().unwrap().1, rate);
            assert_eq!(line.iter().step_by(2).filter(|p| p.1 > 0.0).count(), 2);
            assert_eq!(totals, Totals { requests: 2, failed: 1, input_tokens: 20, output_tokens: 4 });
        }
    }

    #[test]
    fn counts_by_minute_and_client() {
        let mut a = Activity::default();
        let t = 1_800_000_000; // a minute's start
        a.record(&request(t + 5, "Codex", Outcome::Completed));
        a.record(&request(t + 50, "Claude Code", Outcome::Completed));
        a.record(&request(t + 59, "Codex", Outcome::Failed));
        a.record(&request(t + 61, "Codex", Outcome::Completed));
        // One late, for a minute before.
        a.record(&request(t - 30, "Codex", Outcome::Completed));
        let minutes: Vec<(i64, &str, u32, u32)> = a.minutes.iter().map(|m| (m.minute - t / 60, m.client.as_str(), m.requests, m.failed)).collect();
        assert_eq!(minutes, vec![(-1, "Codex", 1, 0), (0, "Codex", 2, 1), (0, "Claude Code", 1, 0), (1, "Codex", 1, 0)]);
        let codex = a.totals("Codex", t);
        assert_eq!((codex.requests, codex.failed, codex.input_tokens), (3, 1, 30));
        // Two-minute stretches over the last four minutes: a step each.
        let s = a.series("Codex", t + 61, 4, 2);
        assert_eq!(s.len(), 4);
        assert_eq!(s.iter().map(|(_, v)| *v).collect::<Vec<_>>(), vec![0.5, 0.5, 1.5, 1.5]);
        assert_eq!(s[0].0 as i64, (t / 60 - 2) * 60);
        // A day on, it's gone.
        a.record(&request(t + KEEP_MINUTES * 60 + 120, "Codex", Outcome::Completed));
        assert_eq!(a.minutes.len(), 1);
        assert_eq!(a.clients()[..2], ["Claude Code".to_owned(), "Codex".to_owned()]);
    }
}
