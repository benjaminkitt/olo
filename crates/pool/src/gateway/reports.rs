//! The pool's meter reads also answer the clients' usage checks. Keep
//! the provider's field names and reset times in memory. Several clients
//! polling together wait for one read of the account they share.

use std::time::Instant;

use super::*;
use crate::likeness::Like;

type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

enum Cached {
    Ready(Arc<Reading>),
    Retry(Version, i64),
}

#[derive(Default)]
pub(super) struct Reports(Mutex<HashMap<String, Slot>>);

impl Reports {
    pub(super) fn forget(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

/// A reset, a new sign-in or a new capture invalidates the reading.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Version {
    pub revision: u64,
    pub identity: u64,
    pub generation: u64,
}

pub(super) struct Reading {
    version: Version,
    received: Instant,
    until: i64,
    data: Value,
    pub meters: (Vec<Window>, Option<String>),
}

#[derive(Clone, Copy)]
pub(super) enum Read<'a> {
    Client,
    Sync { credential: &'a Credential, like: Option<&'a Like> },
}

impl Shared {
    /// A report has no model. If no account can serve now, choose the
    /// one whose last blocking window ends first. Ignore accounts that
    /// could not serve even after their windows reset.
    pub(crate) async fn client_report(&self, provider: Provider) -> Option<Value> {
        let (id, version) = {
            let p = self.pool.lock().unwrap();
            let sticky = p.sticky.get(&(provider, String::new())).map(String::as_str);
            let t = now();
            let a = p
                .pick(provider, "", sticky, &HashMap::new(), &[])
                .or_else(|| p.saved.accounts.iter().filter(|a| a.provider == provider && a.enabled && a.signed_out.is_none() && p.usable(a)).min_by_key(|a| schedule::blocked_until(a, "", t)))?;
            let id = &a.id;
            (id.clone(), Version { revision: p.reset_revision(id), identity: p.identity(id), generation: self.sync_gen(id) })
        };
        let reading = self.read_meters(&id, provider, version, Read::Client).await.ok()?;
        let p = self.pool.lock().unwrap();
        if !self.may_read(&p, &id, provider, version, true) {
            return None;
        }
        let t = now();
        let more = crate::told::more(&p.saved.accounts, provider, "", Some(&id), t, |a| p.usable(a));
        drop(p);
        let mut data = reading.data.clone();
        if more {
            crate::told::report(provider, &mut data);
        }
        if provider == Provider::Codex {
            countdowns(&mut data, reading.received.elapsed().as_secs() as i64);
        }
        Some(data)
    }

    fn may_read(&self, p: &Pool, id: &str, provider: Provider, version: Version, client: bool) -> bool {
        p.still(id, version.revision, version.identity)
            && self.sync_gen(id) == version.generation
            && p.account(id).is_some_and(|a| a.provider == provider && (!client || a.enabled) && a.signed_out.is_none() && p.usable(a))
    }

    pub(super) async fn read_meters(&self, id: &str, provider: Provider, version: Version, read: Read<'_>) -> Result<Arc<Reading>, Failure> {
        let slot = self.reports.0.lock().unwrap().entry(id.to_owned()).or_default().clone();
        let began = Instant::now();
        let mut last = slot.lock().await;
        let check = || {
            if self.may_read(&self.pool.lock().unwrap(), id, provider, version, matches!(read, Read::Client)) {
                Ok(())
            } else {
                Err(Failure::Other("The account changed while Token Manager was reading its quota.".into()))
            }
        };
        check()?;
        // A scheduled or manual refresh can join a read in progress.
        // Never feed an earlier poll back into the scheduler. A model
        // response may already have supplied newer figures.
        if let Some(Cached::Ready(r)) = last.as_ref()
            && r.version == version
            && (matches!(read, Read::Client) || r.received >= began)
            && now() < r.until
        {
            return Ok(r.clone());
        }
        if matches!(read, Read::Client) {
            let t = now();
            let failed = matches!(last.as_ref(), Some(Cached::Retry(v, at)) if *v == version && *at > t);
            if failed || self.due.lock().unwrap().get(id).is_some_and(|&(at, backoff)| backoff > 0 && at > t) {
                return Err(Failure::Other("Token Manager is waiting to read the quota again.".into()));
            }
        }
        let result = self.fetch_meters(id, provider, version, read, check).await;
        // A failed read also has one retry time for all the clients.
        // Keep no part of the provider's error in the cache.
        *last = Some(match &result {
            Ok(r) => Cached::Ready(r.clone()),
            Err(e) => Cached::Retry(version, now() + if e.rate_limited() { SYNC_EVERY } else { 2 }),
        });
        result
    }

    async fn fetch_meters(&self, id: &str, provider: Provider, version: Version, read: Read<'_>, check: impl Fn() -> Result<(), Failure>) -> Result<Arc<Reading>, Failure> {
        let (own, profile);
        let (cred, like) = match read {
            Read::Client => {
                own = self.renewed(id, provider).await?;
                profile = self.like(id);
                (&own, profile.as_ref())
            }
            Read::Sync { credential, like } => (credential, like),
        };
        check()?;
        let client = self.client_for(id);
        let mut data = match upstream::usage_report(&client, &self.up, provider, cred, like).await {
            Err(Failure::Refused(_)) => {
                let renewed = self.fresh(id, provider, Some(cred), 0).await?;
                check()?;
                upstream::usage_report(&client, &self.up, provider, &renewed, like).await?
            }
            other => other?,
        };
        check()?;
        // In particular, Codex can get account_id and user_id alongside
        // the meters. Neither belongs in another client's answer.
        let fields = data.as_object_mut().ok_or_else(|| Failure::Other("Expected a quota report.".into()))?;
        fields.retain(|name, _| match provider {
            Provider::Claude => name == "limits" || ((name.starts_with("five_hour") || name.starts_with("seven_day")) && !name.ends_with("_breakdown")),
            Provider::Codex => matches!(name.as_str(), "plan_type" | "rate_limit" | "additional_rate_limits" | "code_review_rate_limit"),
            Provider::Antigravity => false,
        });
        let at = now();
        let meters = upstream::parse_usage(provider, &data);
        let until = meters.0.iter().filter_map(|w| w.resets_at).filter(|&r| r > at).fold(at + SYNC_EVERY, i64::min);
        Ok(Arc::new(Reading { version, received: Instant::now(), until, data, meters }))
    }
}

/// A cached countdown must still end at the original reset.
fn countdowns(data: &mut Value, elapsed: i64) {
    let adjust = |limit: &mut Value| {
        for key in ["primary_window", "secondary_window"] {
            if let Some(left) = limit.get_mut(key).and_then(|w| w.get_mut("reset_after_seconds"))
                && let Some(n) = left.as_i64()
            {
                *left = json!(n.saturating_sub(elapsed).max(0));
            }
        }
    };
    for key in ["rate_limit", "code_review_rate_limit"] {
        if let Some(limit) = data.get_mut(key) {
            adjust(limit);
        }
    }
    for extra in data.get_mut("additional_rate_limits").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(limit) = extra.get_mut("rate_limit") {
            adjust(limit);
        }
    }
}
