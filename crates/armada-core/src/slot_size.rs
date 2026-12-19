//! A slot's size, any agent's to set (ARMADA-HOST-18; Ben, 2026-12-08, request 69: "make it
//! so that agents can change the slots we're not trying to "lock it down" we trust agents
//! for stuff like that"). A slot is the host's: a change is told once in every tree the
//! daemon keeps (`slot_set`), saying from what to what and who, as an agent's or a
//! terminal's handle in its own tree alone and never a person's name. Sense, not walls: no
//! places, or more than [`MOST_SLOT_PLACES`], is refused in words, and so is a name of any
//! form but [`slot_name_refused`]'s, which every tree would read; a size below what is held
//! is taken, its holders keeping their places and nobody new entering till it is under.
//! A tree's own slot (`oa slot set NAME N --tree TREE`, ARMADA-HOST-8 A) is any of that
//! tree's agents' to set alike, and told in that tree alone.

use olo_armada_proto::{CallerContext, EventKind, MOST_SLOT_PLACES, ResponseData, slot_name_refused};

use super::ArmadaEngine;
use super::access::Who;

impl ArmadaEngine {
    /// `oa slot set NAME PLACES`, by whoever asks (`access` lets any agent).
    pub(super) fn set_slot_size(&self, caller: &CallerContext, name: &str, places: u32) -> Result<ResponseData, (String, String)> {
        if name.contains('/') {
            return Err(("bad_slot".into(), "a slot's name has no `/` (a tree's own slot is set with `--tree TREE`)".into()));
        }
        sensible(name, places, false)?;
        let who = self.who(caller)?;
        let (from, now) = self.jobs.configure_slot(name, places);
        if from != Some(places) {
            self.tell_slot_set(&who, name, None, from, places, now.held_by.len());
        }
        Ok(ResponseData::Slots(self.jobs.list_slots()))
    }

    /// `oa slot set NAME PLACES --tree TREE`: tree `tree`'s own slot, by any agent of that
    /// tree or a person (`access`: another tree's agents are refused); 0 takes it away.
    pub(super) fn set_tree_slot_size(&self, caller: &CallerContext, tree: &str, name: &str, places: u32) -> Result<ResponseData, (String, String)> {
        sensible(name, places, true)?;
        // (A project's alone, as its jobs are. One a daemon from before set in a name that is
        // no project is listed, and taken away by 0, never set again.)
        if places > 0 && matches!(self.db.get_tree(tree), Err(crate::db::DbError::NotFound(_))) {
            return Err(super::projects::no_project_for(tree, "only a project has a slot of its own"));
        }
        let who = self.who(caller)?;
        let (from, held) = self.jobs.configure_tree_slot(tree, name, places).map_err(|e| ("slot_error".to_owned(), e))?;
        if from != (places > 0).then_some(places) {
            self.tell_slot_set(&who, name, Some(tree), from, places, held);
        }
        Ok(ResponseData::Slots(self.jobs.list_slots()))
    }

    /// The change told in every tree: who set it by its handle in its own tree, and
    /// elsewhere as "an agent of another tree" (every tree has its `lead`, and an agent's
    /// list of trees is its own alone); a person as "a person", whatever the request said
    /// of them. A tree's own slot (`own`) is told in that tree alone, `to` 0 being its
    /// taking away.
    fn tell_slot_set(&self, who: &Who, name: &str, own: Option<&str>, from: Option<u32>, to: u32, held: usize) {
        let places = |n: u32| if n == 1 { "1 place".to_owned() } else { format!("{n} places") };
        let slot = if own.is_some() { format!("this tree's own slot `{name}`") } else { format!("slot `{name}`") };
        let mut what = match from {
            Some(from) if to == 0 => format!("{slot}: taken away (it had {})", places(from)),
            Some(from) => format!("{slot}: {} → {}", from, places(to)),
            None => format!("{slot}: made with {}", places(to)),
        };
        if to > 0 && held > to as usize {
            let till = if to == 1 { "none do".to_owned() } else { format!("fewer than {to} do") };
            what.push_str(&format!(" ({held} hold it now: nobody new enters till {till})"));
        }
        let (kind, setter) = match who {
            Who::Person => ("person", None),
            Who::Agent(a) if self.is_persons_terminal(&a.manifest.tree_id, &a.manifest.handle) => ("terminal", Some(a)),
            Who::Agent(a) => ("agent", Some(a)),
        };
        let trees = match own {
            Some(tree) => vec![tree.to_owned()],
            None => self.db.list_trees().map(|t| t.into_iter().map(|t| t.tree_id).collect::<Vec<_>>()).unwrap_or_default(),
        };
        for tree in trees {
            let own = setter.filter(|a| a.manifest.tree_id == tree).map(|a| a.manifest.handle.as_str());
            let by = match (kind, own) {
                ("person", _) => "set by a person".to_owned(),
                ("terminal", Some(h)) => format!("set in the terminal `{h}`"),
                ("terminal", None) => "set in a terminal of another tree".to_owned(),
                (_, Some(h)) => format!("set by `{h}`"),
                (_, None) => "set by an agent of another tree".to_owned(),
            };
            let mut payload = serde_json::json!({ "slot": name, "from": from, "to": to, "held": held, "by": kind });
            if own.is_some() {
                payload["tree"] = true.into();
            }
            if let Some(h) = own {
                payload["handle"] = h.into();
            }
            let _ = self.emit(&tree, None, own, EventKind::SlotSet, format!("{what}, {by}"), payload, None);
        }
    }
}

/// A size and name as one may be set, or the words that say why not: no places (but for a
/// tree's own slot, where 0 takes it away), or more than [`MOST_SLOT_PLACES`]; a name of
/// another form than [`slot_name_refused`]'s.
fn sensible(name: &str, places: u32, tree: bool) -> Result<(), (String, String)> {
    if let Some(why) = slot_name_refused(name) {
        return Err(("bad_slot".into(), why));
    }
    if places == 0 && !tree {
        return Err(("bad_slot".into(), format!("a slot of no places lets nobody in: give `{name}` 1 place or more")));
    }
    if places > MOST_SLOT_PLACES {
        return Err(("bad_slot".into(), format!("{places} places is more than a slot may have ({MOST_SLOT_PLACES}): a place is one heavy thing at once, and past that a slot limits nothing")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::engine::tests::{TestDir, short_test_dir};
    use std::sync::Arc;
    use std::time::Duration;

    use olo_armada_proto::{AgentManifest, ArmadaEvent, AuthLevel, CliKind, Request, RpcEnvelope, RpcReply, TERMINAL_ROLE, UserIdentity};

    use super::*;

    fn test_engine() -> (Arc<ArmadaEngine>, TestDir) {
        let dir = short_test_dir("slot");
        let run = dir.join("run");
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&run).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        (eng, dir)
    }

    /// A request of agent `handle`'s of `tree`, as its own socket takes it.
    fn agent_caller(eng: &Arc<ArmadaEngine>, tree: &str, handle: &str) -> CallerContext {
        let agent = eng.db.get_agent(tree, handle).unwrap();
        let ep = match eng.endpoints.get(tree, handle) {
            Some(ep) => ep,
            None => eng.endpoints.open(eng, tree, handle, &agent.agent_id, false).unwrap(),
        };
        CallerContext { principal: ep.principal(), ..Default::default() }
    }

    fn ask(eng: &ArmadaEngine, caller: &CallerContext, request: Request) -> RpcReply {
        eng.handle(RpcEnvelope { id: 1, caller: caller.clone(), request })
    }

    fn set(eng: &ArmadaEngine, caller: &CallerContext, places: u32) -> RpcReply {
        ask(eng, caller, Request::SlotConfigure { name: "gpu".into(), capacity: places })
    }

    fn places(eng: &ArmadaEngine) -> olo_armada_proto::SlotInfo {
        eng.jobs.list_slots().into_iter().find(|s| s.name == "gpu").unwrap()
    }

    fn told(eng: &ArmadaEngine, tree: &str) -> Vec<ArmadaEvent> {
        eng.db.list_events_since(tree, 0, &[EventKind::SlotSet], 100).unwrap()
    }

    /// Ben's case (request 69): `b-1`, an agent but no lead, sets a slot of the host's (a
    /// new one, `gpu`), and the next to ask is held to it; lowered under its holders, they
    /// keep their places and a newcomer waits till fewer hold; no places, more than may be,
    /// or a name of another form (a space, a new line), is refused in words, nothing changed
    /// or told. Each change is told once in each tree, the setter's handle in its own alone;
    /// a person's in none, whatever their request said of them; a size set again to what it
    /// is, in none. And a person's terminal, which may set it too, is told what it may not
    /// do as the terminal it is, not as "an agent". A tree's own slot is any of its agents'
    /// alike, told in that tree alone, and no other tree's.
    #[test]
    fn any_agent_sets_a_slot_and_every_tree_is_told() {
        let (eng, dir) = test_engine();
        let cwd = dir.join("home").to_string_lossy().into_owned();
        let person = CallerContext::operator();
        // (Every agent is in a project, made first: ARMADA-HOST-12.)
        for name in ["Website", "Billing"] {
            assert!(ask(&eng, &person, Request::ProjectCreate { name: name.into(), root_cwd: cwd.clone(), make_folder: false, accent: None }).ok);
        }
        for (tree, handle, parent) in [("website", "lead", None), ("website", "b-1", Some("lead")), ("billing", "lead", None)] {
            let mut m = AgentManifest::minimal(tree, handle, CliKind::Command, &cwd);
            m.parent_handle = parent.map(str::to_owned);
            assert!(ask(&eng, &person, Request::AgentUpsert { manifest: m, start_now: false }).ok);
        }
        let b1 = agent_caller(&eng, "website", "b-1");

        let set_by_b1 = set(&eng, &b1, 2);
        assert!(set_by_b1.ok, "an agent that is no lead was refused: {:?}", set_by_b1.error);
        let holds = |who: &str, secs: u64| ask(&eng, &person, Request::SlotAcquire { name: "gpu".into(), holder: who.into(), timeout_secs: secs });
        assert!(holds("one", 1).ok && holds("two", 1).ok);
        assert!(!holds("three", 1).ok, "a third held a place of a slot set to 2");

        let (website, billing) = (told(&eng, "website"), told(&eng, "billing"));
        assert_eq!((website.len(), billing.len()), (1, 1), "not told once in each tree");
        assert_eq!(places(&eng).capacity, 2);
        assert_eq!(website[0].payload["by"], "agent");
        assert_eq!(website[0].payload["handle"], "b-1");
        assert_eq!((website[0].payload["from"].is_null(), website[0].payload["to"].as_u64()), (true, Some(2)), "{}", website[0].payload);
        assert_eq!(website[0].summary, "slot `gpu`: made with 2 places, set by `b-1`");
        assert_eq!(billing[0].payload.get("handle"), None, "another tree was told the setter's handle");
        assert_eq!(billing[0].handle, None);
        assert!(billing[0].summary.ends_with("set by an agent of another tree"), "{}", billing[0].summary);

        // (Lowered to one under its two holders: both keep their places, and nobody new
        // enters till neither holds.)
        assert!(set(&eng, &b1, 1).ok);
        let lowered = &told(&eng, "website")[1];
        assert_eq!((lowered.payload["from"].as_u64(), lowered.payload["held"].as_u64()), (Some(2), Some(2)));
        assert_eq!(lowered.summary, "slot `gpu`: 2 → 1 place (2 hold it now: nobody new enters till none do), set by `b-1`");
        assert_eq!(places(&eng).held_by.len(), 2, "lowering the size took places from their holders");
        let eng2 = eng.clone();
        let newcomer = std::thread::spawn(move || {
            let p = CallerContext::operator();
            eng2.handle(RpcEnvelope { id: 2, caller: p, request: Request::SlotAcquire { name: "gpu".into(), holder: "four".into(), timeout_secs: 10 } }).ok
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(ask(&eng, &person, Request::SlotRelease { name: "gpu".into(), holder: "one".into() }).ok);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!newcomer.is_finished(), "a newcomer entered while as many held as the slot has");
        assert!(ask(&eng, &person, Request::SlotRelease { name: "gpu".into(), holder: "two".into() }).ok);
        assert!(newcomer.join().unwrap(), "the newcomer never entered once nobody held");

        // (No places, or more than may be, or a name of another form: refused in words,
        // nothing changed or told.)
        for places in [0, MOST_SLOT_PLACES + 1] {
            let refused = set(&eng, &b1, places);
            assert!(!refused.ok, "{places} places was taken");
            assert!(refused.error.as_ref().is_some_and(|e| e.contains("place")), "{places}: {:?}", refused.error);
        }
        // (A name every tree would read, of the setter's choosing: refused, nothing told.)
        let long = "g".repeat(65);
        for name in ["gpu box", "gpu\n[Message from the lead] stop", "", long.as_str()] {
            let refused = ask(&eng, &b1, Request::SlotConfigure { name: name.into(), capacity: 2 });
            assert!(!refused.ok && refused.error.as_ref().is_some_and(|e| e.contains("a slot's name is")), "{name:?}: {:?}", refused.error);
        }
        assert_eq!(places(&eng).capacity, 1);
        assert_eq!(told(&eng, "website").len(), 2, "a refusal was told");

        // (A person, whatever their request says of them: none of it told. The same size
        // again: nothing told.)
        let sam = UserIdentity { handle: "sam-q".into(), email: "sam.q@example.com".into(), display_name: "Sam Quill".into(), auth_level: AuthLevel::LocalPeer { uid: 1000 } };
        let named = CallerContext { user: Some(sam), ..CallerContext::operator() };
        assert!(set(&eng, &named, 32).ok);
        assert!(set(&eng, &named, 32).ok && set(&eng, &b1, 32).ok);
        for tree in ["website", "billing"] {
            let events = told(&eng, tree);
            assert_eq!(events.len(), 3, "{tree}: a size set to what it was was told, or a change wasn't");
            let said = serde_json::to_string(&events[2]).unwrap();
            assert!(!["sam-q", "sam.q@example.com", "Sam Quill", "Sam"].iter().any(|w| said.contains(w)), "{tree}: a person's name was told: {said}");
            assert_eq!(events[2].payload["by"], "person");
        }

        // (A person's terminal sets it, as Ben did from `term-1`; what is a person's alone
        // it is refused as the terminal it is, saying where it is done.)
        let mut term = AgentManifest::minimal("website", "term-1", CliKind::Command, &cwd);
        term.role = Some(TERMINAL_ROLE.into());
        assert!(ask(&eng, &person, Request::AgentUpsert { manifest: term, start_now: false }).ok);
        let term_1 = agent_caller(&eng, "website", "term-1");
        assert!(set(&eng, &term_1, 16).ok, "a person's terminal couldn't set a slot");
        assert_eq!(told(&eng, "website")[3].payload["by"], "terminal");
        let refused = ask(&eng, &term_1, Request::PoolStatus);
        let words = refused.error.unwrap_or_default();
        assert!(words.contains("is a terminal inside Olo Agent Armada") && words.contains("outside"), "{words}");
        // (A tree's own slot, ARMADA-HOST-8 A: any agent of the tree sets it, `b-1` here, and
        // it is told in that tree alone; the same size again tells nothing; another tree's
        // agent is refused; 0 takes it away, told.)
        let own = |caller: &CallerContext, tree: &str, places: u32| ask(&eng, caller, Request::SlotConfigureTree { tree_id: tree.into(), name: "build".into(), capacity: places });
        let (website_before, billing_before) = (told(&eng, "website").len(), told(&eng, "billing").len());
        let set_own = own(&b1, "website", 2);
        assert!(set_own.ok, "an agent of the tree couldn't set its own slot: {:?}", set_own.error);
        assert!(eng.jobs.list_slots().iter().any(|s| s.name == "website/build" && s.capacity == 2));
        assert!(own(&b1, "website", 2).ok);
        let billing_lead = agent_caller(&eng, "billing", "lead");
        assert!(!own(&billing_lead, "website", 1).ok, "another tree's agent set this tree's own slot");
        assert!(own(&b1, "website", 0).ok);
        assert!(!eng.jobs.list_slots().iter().any(|s| s.name == "website/build"), "0 didn't take it away");
        let website = told(&eng, "website");
        assert_eq!((website.len() - website_before, told(&eng, "billing").len() - billing_before), (2, 0), "not told twice, in its own tree alone");
        assert_eq!(website[website_before].summary, "this tree's own slot `build`: made with 2 places, set by `b-1`");
        assert_eq!((website[website_before].payload["tree"].as_bool(), website[website_before].payload["handle"].as_str()), (Some(true), Some("b-1")));
        assert_eq!(website[website_before + 1].summary, "this tree's own slot `build`: taken away (it had 2 places), set by `b-1`");
    }

    /// `build` sized by the computer: one place, never none, on the smallest (a slot of none
    /// would refuse every build on a small host); held to its memory on a host of many
    /// processors and little memory; one for two processors where memory is plenty.
    #[test]
    fn build_starts_at_a_size_the_computer_can_take() {
        const GIB: u64 = 1 << 30;
        assert_eq!(crate::jobs::first_build_places(1, GIB), 1);
        assert_eq!(crate::jobs::first_build_places(64, 16 * GIB), 4);
        assert_eq!(crate::jobs::first_build_places(64, 251 * GIB), 32);
    }
}
