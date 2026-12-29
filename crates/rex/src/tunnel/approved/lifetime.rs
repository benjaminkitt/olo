//! A forward has at most one deadline. The relay loop calls `deadline`
//! after accepting or finishing a connection. There is no idle polling.

use crate::RexError;
use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

#[cfg(test)]
mod tests;

/// Durations in seconds. An unset lifetime keeps the ordinary session rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    After(u32),
    Idle(u32),
}

impl Lifetime {
    fn span(self) -> Duration {
        let (Self::After(seconds) | Self::Idle(seconds)) = self;
        Duration::from_secs(seconds.into())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Saved {
    lifetime: Lifetime,
    when: SystemTime,
    remaining: Duration,
}

pub(super) struct Timer {
    pub(super) lifetime: Lifetime,
    state: Mutex<State>,
}

struct State {
    due: Option<Instant>,
    // Set when the timer closed this listener. True means the server
    // confirmed the close too.
    closed: Option<bool>,
}

impl Timer {
    pub(super) fn start(lifetime: Lifetime, now: Instant) -> Self {
        Self { lifetime, state: Mutex::new(State { due: Some(now + lifetime.span()), closed: None }) }
    }

    pub(super) fn deadline(&self, busy: bool, now: Instant) -> Option<Instant> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.lifetime, Lifetime::Idle(_)) {
            if busy {
                state.due = None;
            } else if state.due.is_none() {
                state.due = Some(now + self.lifetime.span());
            }
        }
        state.due
    }

    pub(super) fn elapsed(&self, now: Instant) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).due.is_some_and(|end| now >= end)
    }

    pub(super) fn finish(&self, confirmed: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = Some(confirmed);
    }

    pub(super) fn closed(&self) -> Option<bool> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub(super) fn save(&self, now: Instant, when: SystemTime) -> Saved {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // A live connection ends at exec. Its idle period begins then.
        let remaining = state.due.map_or_else(|| self.lifetime.span(), |end| end.saturating_duration_since(now));
        Saved { lifetime: self.lifetime, when, remaining }
    }
}

impl Saved {
    pub(super) fn restore(&self, now: Instant, wall: SystemTime) -> Result<Timer, RexError> {
        // A stale or ambiguous handoff cannot extend the approved lifetime.
        let expired = || RexError::Closed("This forward expired. Check the host for a remaining listener.".into());
        if self.remaining > self.lifetime.span() {
            return Err(expired());
        }
        let gap = wall.duration_since(self.when).map_err(|_| expired())?;
        let remaining = self.remaining.checked_sub(gap).filter(|d| !d.is_zero()).ok_or_else(expired)?;
        Ok(Timer { lifetime: self.lifetime, state: Mutex::new(State { due: Some(now + remaining), closed: None }) })
    }
}
