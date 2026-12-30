//! A pin's kind, on the daemon's side ([`olo_armada_proto::pin_kinds`]): one truth about it.
//! A pin that says a kind has, as its view, that kind's expansion of its data, made with the
//! kind's version it says; every road that sets its data (`PinSet`, `PinData`, its source's
//! run) makes its view again here, and a road that sets its view by hand (`PinSet` with a
//! view) clears its kind. Data that hasn't the kind's shape is refused whole, naming the
//! key (with both versions where the pin's view was made by another), and the pin stays as
//! it was. A kind is data, not power: what it makes is a view such as an agent could set
//! by hand, checked as any (its bounds as it is made, its size as a view's).

use olo_armada_proto::{PIN_ASK_EVERY_MS, PIN_ASKS_MOST, PIN_MAX_BYTES, PinInfo, pin_kinds};

/// `pin`'s view become `view`: the folds of sections it no longer has go with them, so a
/// section of that id made later starts as it says.
pub(crate) fn view_set(pin: &mut PinInfo, view: serde_json::Value) {
    pin.view = view;
    let ids = olo_armada_proto::pin_view::section_ids(&pin.view);
    pin.folds.retain(|id, _| id.is_empty() || ids.contains(id));
}

/// `pin`'s view made again of its data by its kind, with this build's version of it, where
/// it says one, and the view it had: else, in words, why not, and the pin as it was.
pub(crate) fn made(pin: &mut PinInfo) -> Result<Option<serde_json::Value>, String> {
    let Some(name) = pin.kind.clone() else { return Ok(None) };
    let Some(kind) = pin_kinds::kind(&name) else {
        return Err(format!("pin `{}` is a {name}, a kind this host's Olo Agent Armada doesn't make ({}): set it again with --kind of one of them, or --view", pin.name, pin_kinds::names()));
    };
    let version = kind.version();
    let view = kind.expand(&pin.data).map_err(|why| {
        let shape = format!("its shape: oa pin kind {name}");
        match pin.kind_version {
            Some(was) if was != version => format!("pin `{}`'s data isn't a {name}'s of this host's version {version} (its view was made with version {was}): {why} ({shape})", pin.name),
            _ => format!("pin `{}`'s data isn't a {name}'s: {why} ({shape})", pin.name),
        }
    })?;
    let bytes = serde_json::to_vec(&view).map_or(usize::MAX, |v| v.len());
    if bytes > PIN_MAX_BYTES {
        return Err(format!("the view a {name} makes of this data would be more than {} KiB as JSON: less data", PIN_MAX_BYTES / 1024));
    }
    let was = std::mem::take(&mut pin.view);
    view_set(pin, view);
    pin.kind_version = Some(version);
    waits_set(pin);
    Ok(Some(was))
}

/// What `pin` waits on the person for worked out again from its kind and data
/// ([`pin_kinds::waiting`]): what they were told of kept where it still waits, the rest
/// let go (a question answered, then asked again, is told again). Telling them of what is
/// new is the engine's, as the pin is saved (`ArmadaEngine::pin_waits_told`).
pub(crate) fn waits_set(pin: &mut PinInfo) {
    let waiting = pin.kind.as_deref().and_then(|kind| pin_kinds::waiting(kind, &pin.data));
    pin.waits = waiting.map(|w| {
        let was = pin.waits.take().unwrap_or_else(|| olo_armada_proto::PinWaits { on: w.on, open: 0, told: Default::default(), asked: None, tell_at: None });
        let mut told = was.told;
        told.retain(|key, _| w.items.iter().any(|(k, _)| k == key));
        let asked = was.asked.filter(|id| told.values().any(|t| t == id));
        let tell_at = was.tell_at.filter(|_| w.items.iter().any(|(k, _)| !told.contains_key(k)));
        olo_armada_proto::PinWaits { on: w.on, open: u32::try_from(w.items.len()).unwrap_or(u32::MAX), told, asked, tell_at }
    });
}

impl super::ArmadaEngine {
    /// A new ask for the person by agent `handle` with pin `pin` of `tree_id` (its
    /// `--attention`, or what it waits on told): refused, in words, where the pin asked in
    /// the last [`PIN_ASK_EVERY_MS`], or the agent asked [`PIN_ASKS_MOST`] times in that
    /// while, whichever its pins; else counted with the agent's asks, kept apart from its
    /// pins (`daemon_meta`, one row an agent), which a pin removed and set again doesn't
    /// empty as it empties the pin's. The time of the ask.
    pub(super) fn pin_ask_counted(&self, tree_id: &str, pin: &PinInfo, handle: &str) -> Result<i64, (String, String)> {
        let now = self.clock_ms();
        let every = PIN_ASK_EVERY_MS / 60_000;
        if let Some(at) = pin.asked_at.filter(|at| now - at < PIN_ASK_EVERY_MS) {
            let wait = (at + PIN_ASK_EVERY_MS - now + 59_999) / 60_000;
            return Err(("pin_asked_lately".into(), format!("pin `{}` asked for the person {} min ago: a pin asks once in {every} min (again in {wait} min)", pin.name, (now - at) / 60_000)));
        }
        let kept_as = crate::db::pin_asks_key(tree_id, handle);
        let mut lately: Vec<i64> = self.db.get_meta(&kept_as).map_err(|e| e.refusal())?.and_then(|kept| serde_json::from_str(&kept).ok()).unwrap_or_default();
        lately.retain(|at| now - at < PIN_ASK_EVERY_MS);
        if lately.len() >= PIN_ASKS_MOST {
            let first = lately.iter().copied().min().unwrap_or(now);
            let wait = (first + PIN_ASK_EVERY_MS - now + 59_999) / 60_000;
            return Err((
                "pin_asks_often".into(),
                format!("you asked for the person {} times in the last {every} min: an agent asks at most {PIN_ASKS_MOST} times in {every} min, whichever its pins (again in {wait} min)", lately.len()),
            ));
        }
        lately.push(now);
        self.db.set_meta(&kept_as, serde_json::to_string(&lately).ok().as_deref()).map_err(|e| e.refusal())?;
        Ok(now)
    }

    /// What pin `pin` of `tree_id` waits on ([`PinInfo::waits`], as `by` sets it, about to
    /// be saved) that the person hasn't been told of, told in one ask, for
    /// [`Self::pin_asked`] once the pin is saved. None where nothing is new; where a person
    /// set it (they know), or an ask of its agent's from the last [`PIN_ASK_EVERY_MS`]
    /// stands (that tells them), it is counted as told; where the ask limits hold it (the
    /// pin asked lately, or its agent as often as it may: [`Self::pin_ask_counted`]), the
    /// daemon tells it by itself once they allow ([`Self::pin_tell_held_later`]), or a set
    /// before then does. So twenty sets in a row tell once, and a question added later is
    /// told as soon as the limits allow, with no set.
    pub(super) fn pin_waits_told(&self, tree_id: &str, pin: &mut PinInfo, by: &super::activity::Actor) -> Option<super::activity::PinAsk> {
        let waiting = pin.kind.as_deref().and_then(|kind| pin_kinds::waiting(kind, &pin.data))?;
        let told = &pin.waits.as_ref()?.told;
        let new: Vec<(String, String)> = waiting.items.into_iter().filter(|(key, _)| !told.contains_key(key)).collect();
        if new.is_empty() {
            return None;
        }
        let standing = pin.attention.as_ref().filter(|a| self.clock_ms() - a.since < PIN_ASK_EVERY_MS).map(|a| a.ask_id.clone());
        let ask = match (by.handle.as_deref(), standing) {
            (None, _) => None,
            (Some(_), Some(standing)) => Some((standing, None)),
            (Some(handle), None) => match self.pin_ask_counted(tree_id, pin, handle) {
                Ok(at) => Some((olo_armada_proto::new_id(), Some(at))),
                Err(_) => {
                    let at = self.pin_may_ask_at(tree_id, pin, handle);
                    if let Some(waits) = pin.waits.as_mut() {
                        waits.tell_at = Some(at);
                    }
                    self.pin_tell_held_later(tree_id, &pin.name);
                    return None;
                }
            },
        };
        let waits = pin.waits.as_mut()?;
        let ask_id = ask.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();
        for (key, _) in &new {
            waits.told.insert(key.clone(), ask_id.clone());
        }
        waits.tell_at = None;
        let (ask_id, at) = ask?;
        let at = at?;
        waits.asked = Some(ask_id.clone());
        pin.asked_at = Some(at);
        let why = match new.as_slice() {
            [(_, first), rest @ ..] if !rest.is_empty() => format!("{first} (and {} more)", rest.len()),
            [(_, only)] => only.clone(),
            _ => String::new(),
        };
        Some(super::activity::PinAsk { ask_id, why: olo_armada_proto::pin_words(&why), waits: Some(waits.on) })
    }

    /// The pins' waits worked out for those a daemon from before them kept (a decision, a
    /// plan, with none): counted on the tab from now, as told (what waited then is the
    /// tab's count, not a burst of notes). And what the ask limits held from the person as
    /// the last daemon ended, told once they allow ([`Self::pin_tell_held_later`]). As the
    /// daemon starts (`run_daemon`), its socket bound: under the pins' writes' lock, as any
    /// write of a pin, so a set that comes meanwhile isn't written over.
    pub fn take_up_waits(&self) {
        let _writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        for mut pin in self.db.pins_of_kinds_uncounted(&["decision", "plan"]).unwrap_or_default() {
            waits_set(&mut pin);
            let Some(waits) = pin.waits.as_mut() else { continue };
            let waiting = pin.kind.as_deref().and_then(|kind| pin_kinds::waiting(kind, &pin.data)).map(|w| w.items).unwrap_or_default();
            waits.told = waiting.into_iter().map(|(key, _)| (key, String::new())).collect();
            let _ = self.db.save_pin(&pin);
        }
        for pin in self.db.pins_waiting().unwrap_or_default() {
            if held(&pin) {
                self.pin_tell_held_later(&pin.tree_id, &pin.name);
            }
        }
    }

    /// When agent `handle`'s pin `pin` of `tree_id` may ask the person next, on the
    /// engine's clock: now, or once the pin's own [`PIN_ASK_EVERY_MS`] since its last ask
    /// has passed and its agent has fewer than [`PIN_ASKS_MOST`] asks in the last one
    /// ([`Self::pin_ask_counted`]'s limits).
    fn pin_may_ask_at(&self, tree_id: &str, pin: &PinInfo, handle: &str) -> i64 {
        let now = self.clock_ms();
        let own = pin.asked_at.map_or(now, |at| at + PIN_ASK_EVERY_MS);
        let kept: Option<String> = self.db.get_meta(&crate::db::pin_asks_key(tree_id, handle)).ok().flatten();
        let mut lately: Vec<i64> = kept.and_then(|kept| serde_json::from_str(&kept).ok()).unwrap_or_default();
        lately.retain(|at| now - at < PIN_ASK_EVERY_MS);
        lately.sort_unstable();
        let agent = if lately.len() >= PIN_ASKS_MOST { lately[lately.len() - PIN_ASKS_MOST] + PIN_ASK_EVERY_MS } else { now };
        own.max(agent).max(now)
    }

    /// What pin `name` of `tree_id` waits on that the ask limits held from the person
    /// ([`Self::pin_waits_told`]), told by the daemon itself once they allow, with no set
    /// of the pin: in one ask, by its agent, for all that is held then. One wait a pin, on
    /// a thread of its own on the engine's clock (one sleep on a host), ending once nothing
    /// is held there (told, answered, the pin gone) or the engine ends.
    pub(super) fn pin_tell_held_later(&self, tree_id: &str, name: &str) {
        let key = (tree_id.to_owned(), name.to_owned());
        if !self.held_tells.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
            return;
        }
        let me = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let forget = |eng: &super::ArmadaEngine, key: &(String, String)| {
            eng.held_tells.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        };
        let theirs = key.clone();
        let spawned = std::thread::Builder::new().name("armada-pin-held".into()).spawn(move || {
            // (When it last tried: held still after a try the limits allowed (the db said
            // nothing, another ask took the place), tried again a minute on, never at once.)
            let mut tried: Option<i64> = None;
            loop {
                let Some(eng) = me.upgrade() else { return };
                // (Whether anything is held, and the wait's end if so, under the pins'
                // writes: a hold made meanwhile finds this wait still there, or its end.)
                let until = {
                    let _writing = eng.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
                    let pin = eng.db.get_pin(&key.0, &key.1).ok().flatten().filter(held);
                    let Some(pin) = pin else {
                        forget(&eng, &key);
                        return;
                    };
                    let at = eng.pin_may_ask_at(&key.0, &pin, &pin.owner);
                    let at = tried.map_or(at, |was| at.max(was + 60_000));
                    // (When, as `oa pin list` says it: put right where it moved.)
                    if pin.waits.as_ref().is_some_and(|w| w.tell_at != Some(at)) {
                        let mut pin = pin;
                        if let Some(waits) = pin.waits.as_mut() {
                            waits.tell_at = Some(at);
                        }
                        let _ = eng.db.save_pin(&pin);
                    }
                    eng.clock_wait_set("pin_held_tell");
                    eng.clock_at() + std::time::Duration::from_millis(u64::try_from(at - eng.clock_ms()).unwrap_or(0))
                };
                drop(eng);
                let Some(eng) = super::ArmadaEngine::when_clock_at(&me, until) else { return };
                tried = Some(eng.clock_ms());
                eng.pin_tell_held(&key.0, &key.1);
            }
        });
        if spawned.is_err() {
            forget(self, &theirs);
        }
    }

    /// What pin `name` of `tree_id` waits on and the person wasn't told of, told now where
    /// the ask limits allow (by its agent), and the pin saved and pushed where that changed
    /// it ([`Self::pin_tell_held_later`]'s, at the end of its wait).
    fn pin_tell_held(&self, tree_id: &str, name: &str) {
        let writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(Some(mut pin)) = self.db.get_pin(tree_id, name) else { return };
        let agent_id = self.db.get_agent(tree_id, &pin.owner).ok().map(|a| a.agent_id);
        let by = super::activity::Actor { handle: Some(pin.owner.clone()), agent_id, ..Default::default() };
        let before = pin.waits.clone();
        let ask = self.pin_waits_told(tree_id, &mut pin, &by);
        if pin.waits == before || self.db.save_pin(&pin).is_err() {
            return;
        }
        drop(writing);
        if let Some(ask) = ask {
            self.pin_asked(tree_id, &by, name, &pin.title, &ask);
        }
        let _ = self.pins_told(tree_id);
    }
}

/// Whether `pin` waits on the person for something they weren't told of.
fn held(pin: &PinInfo) -> bool {
    let Some(waits) = &pin.waits else { return false };
    let waiting = pin.kind.as_deref().and_then(|kind| pin_kinds::waiting(kind, &pin.data)).map(|w| w.items).unwrap_or_default();
    waiting.iter().any(|(key, _)| !waits.told.contains_key(key))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use olo_armada_proto::pin_source::SourceAsk;
    use olo_armada_proto::presence::PlaceTab;
    use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, PinInfo, Request, RpcReply, UserIdentity};
    use serde_json::{Value, json};

    use super::super::ArmadaEngine;
    use super::super::tests::{Present, agent_caller, ask, at, project, test_engine};

    /// Project `site` with b-1, a harness's agent, not started (a command is told nothing of
    /// its sources), working in the test's own folder.
    fn site(eng: &Arc<ArmadaEngine>, work: &std::path::Path) -> CallerContext {
        std::fs::create_dir_all(work).unwrap();
        project(eng, "site");
        let m = AgentManifest::minimal("site", "b-1", CliKind::Claude, work.to_str().unwrap());
        assert!(eng.handle(olo_armada_proto::RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: m, start_now: false } }).ok);
        agent_caller(eng, "site", "b-1")
    }

    fn set(eng: &Arc<ArmadaEngine>, by: &CallerContext, kind: Option<&str>, view: Option<Value>, data: Option<Value>) -> RpcReply {
        ask(
            eng,
            by,
            Request::PinSet {
                tree_id: "site".into(),
                name: "work".into(),
                title: Some("Work".into()),
                view,
                data,
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: kind.map(Into::into),
                board: None,
            },
        )
    }

    fn kept(eng: &Arc<ArmadaEngine>) -> PinInfo {
        eng.db.get_pin("site", "work").unwrap().unwrap()
    }

    /// Two groups, the second's id `web`.
    fn tracker() -> Value {
        json!({ "groups": [{ "title": "API", "id": "api", "items": [{ "text": "Billing endpoints", "state": "done", "who": "b-1" }] }, { "title": "Web", "id": "web", "items": [{ "text": "Checkout page" }] }] })
    }

    /// One truth about a pin's kind: set with a kind, its view is the kind's of its data;
    /// data that hasn't the kind's shape is refused whole, naming the key, by `oa pin data`
    /// and `oa pin set` alike, the pin as it was; data alone, set again, goes the kind's road
    /// (the folds of groups no longer there dropped as at any set); a view set by hand
    /// makes it a pin of no kind. (Faults: a pin that says a kind over a view that isn't
    /// the kind's of its data; bad data half-set; a fold left for a section gone.)
    #[test]
    fn a_kinds_pin_is_always_its_kinds_view_of_its_data() {
        let (eng, dir) = test_engine();
        let b1 = site(&eng, &dir.join("work"));
        let tracker_kind = olo_armada_proto::pin_kinds::kind("tracker").unwrap();
        let made = set(&eng, &b1, Some("tracker"), None, Some(tracker()));
        assert!(made.ok, "{:?}", made.error);
        let pin = kept(&eng);
        assert_eq!((pin.kind.as_deref(), pin.kind_version), (Some("tracker"), Some(tracker_kind.version())));
        assert_eq!(pin.view, tracker_kind.expand(&pin.data).unwrap());
        assert!(ask(&eng, &b1, Request::PinFold { tree_id: "site".into(), names: vec!["work".into()], fold: Some(true), ids: vec!["web".into()], mine: false, bands: Vec::new() }).ok);
        let folded = kept(&eng);
        assert_eq!(folded.folds.get("web"), Some(&true));

        // (Bad data, by either road: refused, naming the key, and nothing of it kept.)
        let bad = json!({ "groups": [{ "title": "API", "items": [{ "state": "done" }] }] });
        for (refused, words) in [
            (ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "work".into(), data: bad.clone(), merge: false, look: false }), "groups[0].items[0]: needs “text”"),
            (set(&eng, &b1, None, None, Some(bad.clone())), "groups[0].items[0]: needs “text”"),
            // (Another kind, of data that isn't its: refused, as it is.)
            (set(&eng, &b1, Some("progress"), None, None), "the data: “groups” isn't one of its keys (note, steps)"),
        ] {
            let why = refused.error.unwrap_or_default();
            assert!(!refused.ok && why.contains(words), "{why}");
            assert_eq!(kept(&eng), folded, "a refused set changed the pin");
        }
        assert!(set(&eng, &b1, Some("progress"), Some(json!({ "type": "text", "text": "x" })), Some(json!({ "steps": [] }))).error.unwrap_or_default().contains("not both"));

        // (Its data alone, again: its kind's view of it, the fold of the group gone dropped.)
        let less = json!({ "groups": [{ "title": "API", "id": "api", "items": [] }] });
        assert!(set(&eng, &b1, None, None, Some(less.clone())).ok);
        let pin = kept(&eng);
        assert_eq!((pin.kind.as_deref(), &pin.view), (Some("tracker"), &tracker_kind.expand(&less).unwrap()));
        assert!(!pin.folds.contains_key("web"), "{:?}", pin.folds);

        // (A view by hand: a pin of no kind, whose data is its own again.)
        assert!(set(&eng, &b1, None, Some(json!({ "type": "text", "text": "{{note}}" })), None).ok);
        let pin = kept(&eng);
        assert_eq!((pin.kind, pin.kind_version), (None, None));
        assert!(ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "work".into(), data: json!({ "note": "free" }), merge: false, look: false }).ok);
        assert_eq!(kept(&eng).view, json!({ "type": "text", "text": "{{note}}" }));
    }

    /// A pin made with a kind's older version: data that fits today's shape is made with
    /// today's view and version; data that doesn't is refused naming the key and both
    /// versions. (Fault: a pin kept at a version its data no longer says, or refused in
    /// words that don't say the kind changed under it.)
    #[test]
    fn a_pin_of_an_older_kind_is_made_again_with_todays_or_says_both_versions() {
        let (eng, dir) = test_engine();
        let b1 = site(&eng, &dir.join("work"));
        assert!(set(&eng, &b1, Some("progress"), None, Some(json!({ "steps": [{ "text": "Build" }] }))).ok);
        let mut older = kept(&eng);
        older.kind_version = Some(0);
        eng.db.save_pin(&older).unwrap();
        let version = olo_armada_proto::pin_kinds::kind("progress").unwrap().version();
        let refused = ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "work".into(), data: json!({ "steps": [{ "txt": "Build" }] }), merge: false, look: false });
        let why = refused.error.unwrap_or_default();
        assert!(why.contains(&format!("version {version}")) && why.contains("version 0") && why.contains("steps[0]"), "{why}");
        assert!(ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "work".into(), data: json!({ "steps": [{ "text": "Build", "state": "done" }] }), merge: false, look: false }).ok);
        assert_eq!(kept(&eng).kind_version, Some(version));
    }

    /// A source's run on a kind's pin goes `oa pin data`'s road: a pin made with an older
    /// version of its kind, its source printing the same data, is made again with today's;
    /// a run that prints data without the kind's shape is the run's failure, naming the
    /// key, told its owner once, the pin keeping its data and its view. (Faults: a pin left
    /// at a version its data no longer says; a source's output set as the data of a kind's
    /// pin whose view it doesn't make; a bad run's data kept.)
    #[test]
    fn a_sources_run_goes_its_kinds_road() {
        let (eng, dir) = test_engine();
        let work = dir.join("work");
        let b1 = site(&eng, &work);
        eng.hold_clock();
        assert!(set(&eng, &b1, Some("tracker"), None, Some(tracker())).ok);
        let today = olo_armada_proto::pin_kinds::kind("tracker").unwrap().version();
        let mut older = kept(&eng);
        older.kind_version = Some(0);
        eng.db.save_pin(&older).unwrap();
        std::fs::write(work.join("good.json"), tracker().to_string()).unwrap();
        std::fs::write(work.join("bad.json"), r#"{"groups":[{"title":"API","items":[{"state":"done"}]}]}"#).unwrap();
        let prints = "if [ -f bad ]; then cat bad.json; else cat good.json; fi";
        let source = SourceAsk::Set { command: vec!["sh".into(), "-c".into(), prints.into()], cwd: None, every_secs: 2, merge: false, always: false };
        assert!(ask(&eng, &b1, Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: "site".into(), name: "work".into(), ask: source }).ok);
        let sam = UserIdentity { handle: "sam".into(), email: String::new(), display_name: "sam".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let mut sams = Present::open(&eng, &sam, None, None);
        sams.says(at("site", PlaceTab::Pins, None));
        let until = Instant::now() + Duration::from_secs(20);
        while kept(&eng).kind_version != Some(today) {
            assert!(Instant::now() < until, "its same data never made it today's version");
            std::thread::sleep(Duration::from_millis(20));
        }
        let before = kept(&eng);
        assert_eq!((&before.data, &before.view), (&tracker(), &olo_armada_proto::pin_kinds::kind("tracker").unwrap().expand(&tracker()).unwrap()));

        std::fs::write(work.join("bad"), "").unwrap();
        eng.turn_clock(4_000);
        let failed = loop {
            if let Some(why) = kept(&eng).source_state.and_then(|s| s.failed) {
                break why;
            }
            assert!(Instant::now() < until, "its run never failed");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(failed.contains("groups[0].items[0]: needs “text”"), "{failed}");
        let after = kept(&eng);
        assert_eq!((&after.data, &after.view), (&before.data, &before.view));
        // (Its owner told after the failure is kept: waited for, then once.)
        let told = || eng.db.list_undelivered_inbox("site", "b-1").unwrap().into_iter().filter(|i| i.kind == olo_armada_proto::InboxKind::PinSourceFailed).count();
        while told() == 0 {
            assert!(Instant::now() < until, "its owner was never told");
            std::thread::sleep(Duration::from_millis(20));
        }
        // (As `oa pin list` says it: a run that changes nothing saves nothing.)
        let last_run = || match ask(&eng, &b1, Request::PinList { tree_id: "site".into() }).data {
            Some(olo_armada_proto::ResponseData::Pins(pins)) => pins.into_iter().find(|p| p.name == "work").and_then(|p| p.source_state).and_then(|s| s.last_run_at),
            _ => None,
        };
        let ran = last_run();
        eng.turn_clock(4_000);
        let again = Instant::now() + Duration::from_secs(20);
        while last_run() == ran {
            assert!(Instant::now() < again, "it never ran again");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(told(), 1, "its owner told more than once");
        sams.close();
    }

    /// A decision's question for the waits' tests: `id`, its words `ID?`, answered where
    /// `answer` is given.
    fn question(id: &str, answer: Option<&str>) -> Value {
        let mut q = json!({ "id": id, "question": format!("{id}?"), "choices": ["yes", "no"] });
        if let Some(answer) = answer {
            q["answer"] = answer.into();
        }
        q
    }

    fn pin_set(eng: &Arc<ArmadaEngine>, by: &CallerContext, name: &str, kind: Option<&str>, view: Option<Value>, data: Value) -> RpcReply {
        let request = Request::PinSet {
            tree_id: "site".into(),
            name: name.into(),
            title: Some(name.into()),
            view,
            data: Some(data),
            owner: None,
            wide: None,
            pictures: None,
            look: false,
            kind: kind.map(Into::into),
            board: None,
        };
        ask(eng, by, request)
    }

    /// How many of project `site`'s pins want the person, as its row in every app says it.
    fn wanting(eng: &Arc<ArmadaEngine>) -> usize {
        match ask(eng, &CallerContext::operator(), Request::TreeList).data {
            Some(olo_armada_proto::ResponseData::Trees(trees)) => trees.iter().find(|t| t.tree_id == "site").map_or(usize::MAX, |t| t.pins_wanting),
            other => panic!("no projects: {other:?}"),
        }
    }

    /// What a pin waits on the person for is its kind's data's, counted once a pin: a
    /// decision while one of its questions has no answer, a plan till it is approved; a
    /// checklist, a running job and a pin of no kind with buttons never wait. The project's
    /// count of pins that want the person says the same: two waiting count 2, one that
    /// waits and asks once, and one goes when its agent sets the last answer, not before.
    /// (Faults: an outstanding decision counted nowhere, Ben 2026-12-10; a pin that waits
    /// and asks counted twice; a count left once answered, or gone while one waits.)
    #[test]
    fn a_pin_waits_by_its_kinds_data_and_is_counted_once_till_its_answer() {
        use olo_armada_proto::PinWaitsOn;
        let (eng, dir) = test_engine();
        let b1 = site(&eng, &dir.join("work"));
        let waits = |name: &str| eng.db.get_pin("site", name).unwrap().unwrap().waits.map(|w| (w.on, w.open));
        let example = |kind: &str| olo_armada_proto::pin_kinds::kind(kind).unwrap().example();

        assert!(pin_set(&eng, &b1, "db", Some("decision"), None, json!({ "questions": [question("db", None), question("host", Some("yes"))] })).ok);
        assert_eq!(waits("db"), Some((PinWaitsOn::Answer, 1)), "one question of two waits");
        assert_eq!(wanting(&eng), 1);
        assert!(pin_set(&eng, &b1, "ci", Some("decision"), None, json!({ "questions": [question("ci", None), question("cd", None)] })).ok);
        assert_eq!(waits("ci"), Some((PinWaitsOn::Answer, 2)));
        assert_eq!(wanting(&eng), 2, "two pins that wait, each once however many questions");
        let mut plan = example("plan");
        assert!(pin_set(&eng, &b1, "plan", Some("plan"), None, plan.clone()).ok);
        assert_eq!(waits("plan"), Some((PinWaitsOn::Approval, 1)));
        plan["approved"] = true.into();
        assert!(pin_set(&eng, &b1, "plan", None, None, plan).ok);
        assert_eq!(waits("plan"), None, "approved");
        let buttons = json!({ "type": "row", "children": [{ "type": "button", "label": "Deploy", "action": "deploy" }] });
        assert!(pin_set(&eng, &b1, "buttons", None, Some(buttons), json!({})).ok);
        assert!(pin_set(&eng, &b1, "list", Some("checklist"), None, example("checklist")).ok);
        assert!(pin_set(&eng, &b1, "job", Some("job"), None, example("job")).ok);
        for name in ["buttons", "list", "job"] {
            assert_eq!(waits(name), None, "{name} waits");
        }
        assert_eq!(wanting(&eng), 2);

        // (Waits and asks: once.)
        assert!(
            ask(&eng, &b1, Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "db".into(), why: Some("Pick before the 3 pm call".into()) }).ok
        );
        assert_eq!(wanting(&eng), 2, "a pin that waits and asks counted twice");
        // (One answer of two set: it waits still. Both: it goes.)
        let one = json!({ "questions": [question("ci", Some("yes")), question("cd", None)] });
        assert!(ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "ci".into(), data: one, merge: false, look: false }).ok);
        assert_eq!((waits("ci"), wanting(&eng)), (Some((PinWaitsOn::Answer, 1)), 2));
        let both = json!({ "questions": [question("ci", Some("yes")), question("cd", Some("no"))] });
        assert!(ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "ci".into(), data: both, merge: false, look: false }).ok);
        assert_eq!((waits("ci"), wanting(&eng)), (None, 1));
        // (A view set by hand: no kind's, and waiting on nothing.)
        assert!(pin_set(&eng, &b1, "db", None, Some(json!({ "type": "text", "text": "Decided" })), json!({})).ok);
        assert_eq!(waits("db"), None);
    }

    /// The person is told once as a pin starts to wait: Activity's Wants You item, from
    /// which each app's note comes. Twenty sets in a row of the same questions tell once; a
    /// question added later is held by the ask limits and told by the daemon once they
    /// allow, with no set, never lost; an `--attention` sent right after the set (`oa pin
    /// set … --attention`) takes its tell over, in its words, and is never refused as asked
    /// lately; a person's own set tells nobody; a pin that waited before the daemon counted
    /// it is counted from the start, never told. Its item is open while what it told of
    /// waits, and answered, by the person who pressed its choice, once its agent sets that
    /// answer. (Faults: no note for an outstanding decision, Ben 2026-12-10; a note at every
    /// set; two notes for `oa pin set --attention`, or its ask refused; a question added
    /// later never told, or told only at a later set.)
    #[test]
    fn the_person_is_told_once_as_a_pin_starts_to_wait_and_again_for_a_new_question() {
        use olo_armada_proto::activity::{ActivityKind, ActivityState};
        use olo_armada_proto::{EventKind, PIN_ASK_EVERY_MS, ResponseData};
        let (eng, dir) = test_engine();
        eng.hold_clock();
        let b1 = site(&eng, &dir.join("work"));
        let sam = super::super::tests::person("sam");
        let told = || eng.db.list_events_since("site", 0, &[EventKind::PinAsked], 100).unwrap();
        let wants = || -> Vec<olo_armada_proto::activity::ActivityItem> {
            let request = Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false };
            match ask(&eng, &sam, request).data {
                Some(ResponseData::Activity(page)) => page.items.into_iter().filter(|i| i.kind == ActivityKind::WantsYou).collect(),
                other => panic!("no page: {other:?}"),
            }
        };
        let pin = |name: &str| eng.db.get_pin("site", name).unwrap().unwrap();

        let one = json!({ "questions": [question("db", None)] });
        for _ in 0..20 {
            assert!(pin_set(&eng, &b1, "db", Some("decision"), None, one.clone()).ok);
        }
        assert_eq!(told().len(), 1, "twenty sets told more than once");
        let items = wants();
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].line.ends_with("waits for your answer on the pin “db”: db?"), "{}", items[0].line);
        assert_eq!(items[0].state, ActivityState::Open);

        // (A question added within the pin's ten minutes: held, not lost; told by the
        // daemon once they have passed, with no set.)
        let two = json!({ "questions": [question("db", None), question("host", None)] });
        assert!(pin_set(&eng, &b1, "db", None, None, two.clone()).ok);
        assert_eq!(told().len(), 1, "told within the pin's ten minutes");
        assert!(!pin("db").waits.unwrap().told.contains_key("host"));
        eng.turn_clock(PIN_ASK_EVERY_MS);
        super::super::tests::until("the held question told", 20, &|| told().len() == 2);
        let all = told();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].payload["why"], "host?", "the new question alone");
        for _ in 0..3 {
            assert!(pin_set(&eng, &b1, "db", None, None, two.clone()).ok);
        }
        assert_eq!(told().len(), 2, "the same questions told again");

        // (`oa pin set … --attention`: the set's tell, in the ask's words. Once.)
        assert!(pin_set(&eng, &b1, "ci", Some("decision"), None, json!({ "questions": [question("ci", None)] })).ok);
        let asked =
            ask(&eng, &b1, Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "ci".into(), why: Some("Pick before the 3 pm call".into()) });
        assert!(asked.ok, "{:?}", asked.error);
        assert_eq!(told().len(), 3, "the set and its ask told twice");
        let ci = pin("ci");
        assert_eq!(ci.attention.map(|a| a.ask_id), ci.waits.unwrap().told.get("ci").cloned());
        let item = wants().into_iter().find(|i| i.line.contains("“ci”")).expect("ci's item");
        assert!(item.line.ends_with("waits for your answer on the pin “ci”: Pick before the 3 pm call"), "{}", item.line);

        // (A person's own set: nobody told.)
        let mine = Request::PinSet {
            tree_id: "site".into(),
            name: "mine".into(),
            title: Some("mine".into()),
            view: None,
            data: Some(json!({ "questions": [question("mine", None)] })),
            owner: Some("b-1".into()),
            wide: None,
            pictures: None,
            look: false,
            kind: Some("decision".into()),
            board: None,
        };
        let set = ask(&eng, &sam, mine);
        assert!(set.ok, "{:?}", set.error);
        assert_eq!(told().len(), 3, "a person's own set told");
        assert!(pin("mine").waits.is_some(), "counted");

        // (Pressed, then answered by its agent: the first tell's item answered, by sam; the
        // second's, of the question still open, open.)
        let press = Request::PinAction {
            owner_id: None,
            expected_created_at: None,
            tree_id: "site".into(),
            name: "db".into(),
            action: "choose:db:0".into(),
            values: json!({}),
            attached: None,
            grid: None,
            ticked: None,
        };
        assert!(ask(&eng, &sam, press).ok);
        let answered = json!({ "questions": [question("db", Some("yes")), question("host", None)] });
        assert!(ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "db".into(), data: answered, merge: false, look: false }).ok);
        let db: Vec<_> = wants().into_iter().filter(|i| i.line.contains("“db”")).collect();
        let first = db.iter().find(|i| i.line.ends_with("db?")).expect("the first tell");
        let second = db.iter().find(|i| i.line.ends_with("host?")).expect("the second");
        assert_eq!((first.state, first.answered_by.as_ref().map(|by| by.name.as_str())), (ActivityState::Answered, Some("sam")));
        assert_eq!(second.state, ActivityState::Open);

        // (Waiting before the daemon counted it: counted as it starts, told never.)
        let mut old = pin("ci");
        (old.name, old.title, old.waits, old.attention) = ("old".into(), "old".into(), None, None);
        eng.db.save_pin(&old).unwrap();
        eng.take_up_waits();
        assert!(pin("old").waits.is_some());
        assert_eq!(told().len(), 3);
        assert!(!wants().iter().any(|i| i.line.contains("“old”")));
    }

    /// What the ask limits hold is told by the daemon itself once they allow, with no set
    /// of the pin: an agent's fourth pin to wait within ten minutes of its three tells is
    /// held, and told once the first of those is ten minutes old, all it holds then in one
    /// ask; what was held as the last daemon ended is told as it starts, once the limits
    /// allow. (Fault: a held question was told only if its agent set the pin again, so
    /// never where it had said its piece and waited for the answer.)
    #[test]
    fn what_the_ask_limits_hold_is_told_by_the_daemon_once_they_allow() {
        use olo_armada_proto::{EventKind, PIN_ASK_EVERY_MS};
        let (eng, dir) = test_engine();
        eng.hold_clock();
        let b1 = site(&eng, &dir.join("work"));
        let told = || eng.db.list_events_since("site", 0, &[EventKind::PinAsked], 100).unwrap();
        let pin = |name: &str| eng.db.get_pin("site", name).unwrap().unwrap();
        let first = eng.clock_ms();
        for name in ["a", "b", "c"] {
            assert!(pin_set(&eng, &b1, name, Some("decision"), None, json!({ "questions": [question(name, None)] })).ok);
            eng.turn_clock(60_000);
        }
        assert_eq!(told().len(), 3);
        // (Its fourth, three minutes after the first: held, a question added meanwhile with it.)
        assert!(pin_set(&eng, &b1, "d", Some("decision"), None, json!({ "questions": [question("d", None)] })).ok);
        assert!(pin_set(&eng, &b1, "d", None, None, json!({ "questions": [question("d", None), question("e", None)] })).ok);
        assert_eq!(told().len(), 3, "told past its agent's three in ten minutes");
        let held = pin("d").waits.unwrap();
        assert!(held.told.is_empty());
        assert_eq!(held.tell_at, Some(first + PIN_ASK_EVERY_MS), "when, as `oa pin list` says it: ten minutes after the first of the three");
        eng.turn_clock(PIN_ASK_EVERY_MS - 3 * 60_000);
        super::super::tests::until("d's held questions told", 20, &|| told().len() == 4);
        let all = told();
        assert_eq!(all[3].payload["why"], "d? (and 1 more)", "both in one ask");
        let d = pin("d").waits.unwrap();
        assert_eq!((d.told.len(), d.told.get("d"), d.asked.as_ref(), d.tell_at), (2, d.told.get("e"), d.told.get("d"), None));

        // (Held as the last daemon ended: its agent's three in ten minutes again (b, c, d),
        // told as the daemon starts once one of those is ten minutes old.)
        let mut kept = pin("a");
        (kept.name, kept.title, kept.waits, kept.asked_at) = ("f".into(), "f".into(), None, None);
        kept.data = json!({ "questions": [question("f", None)] });
        super::made(&mut kept).unwrap();
        eng.db.save_pin(&kept).unwrap();
        eng.take_up_waits();
        assert_eq!(told().len(), 4);
        eng.turn_clock(60_000);
        super::super::tests::until("f's held question told", 20, &|| told().len() == 5);
        assert_eq!(told()[4].payload["why"], "f?");
    }
}
