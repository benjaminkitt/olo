//! How many lines of history every terminal on the host keeps: one number for the host,
//! a person's to choose ([`Request::DaemonScrollback`]), kept in the daemon's store and
//! given to every terminal it starts or takes up from the build before
//! ([`olo_armada_pty::PtyManager::set_scrollback`]). A host where nobody has chosen keeps
//! [`SCROLLBACK_LINES_DEFAULT`].
//!
//! [`Request::DaemonScrollback`]: olo_armada_proto::Request::DaemonScrollback

use olo_armada_proto::{CallerContext, ResponseData, SCROLLBACK_LINES_DEFAULT, SCROLLBACK_LINES_LEAST, SCROLLBACK_LINES_MOST, ServerPush};

use crate::db::Db;
use crate::engine::ArmadaEngine;

type Refusal = (String, String);

/// Where the host's choice is kept in the daemon's store.
const KEPT_AS: &str = "scrollback_lines";

/// The host's choice as its store keeps it; the default where nobody has chosen, or the
/// store holds something out of range.
pub(crate) fn kept(db: &Db) -> u32 {
    db.get_meta(KEPT_AS).ok().flatten().and_then(|n| n.parse().ok()).filter(|n| (SCROLLBACK_LINES_LEAST..=SCROLLBACK_LINES_MOST).contains(n)).unwrap_or(SCROLLBACK_LINES_DEFAULT)
}

/// `n` with its thousands set apart ("25,000").
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl ArmadaEngine {
    /// How many lines of history each terminal on the host keeps: a change's number once
    /// every terminal keeps it, so no read of the host runs ahead of its terminals.
    pub(crate) fn scrollback_lines(&self) -> u32 {
        u32::try_from(self.ptys.scrollback_kept()).unwrap_or(SCROLLBACK_LINES_MOST)
    }

    /// The hold that makes changes of the host's scrollback one at a time
    /// (`scrollback_change`), once any change made meanwhile is done: where a test watches, it
    /// is told when this one has to wait.
    fn one_change(&self) -> olo_sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        match self.scrollback_change.try_lock() {
            Ok(free) => return free,
            Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(waits) = self.scrollback_waits.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = waits.send("waiting");
                }
            }
        }
        self.scrollback_change.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Request::DaemonScrollback`](olo_armada_proto::Request::DaemonScrollback), asked by
    /// `caller`: every terminal keeps `lines` lines from now on, kept for the daemon's next
    /// start, every app told, and an item of People in each project. Fewer than now only
    /// where `lower` says the person was asked, against what the host keeps once any change
    /// made at the same time is done (`scrollback_change`).
    pub(crate) fn set_scrollback(&self, caller: &CallerContext, lines: u32, lower: bool) -> Result<ResponseData, Refusal> {
        if self.resolve_caller_agent(caller)?.is_some() {
            return Err(("scrollback_is_a_persons".into(), "Only people can change a host’s scrollback.".into()));
        }
        if !(SCROLLBACK_LINES_LEAST..=SCROLLBACK_LINES_MOST).contains(&lines) {
            return Err(("scrollback_out_of_range".into(), format!("Scrollback can be {} to {} lines.", thousands(SCROLLBACK_LINES_LEAST), thousands(SCROLLBACK_LINES_MOST))));
        }
        let _changing = self.one_change();
        let before = self.scrollback_lines();
        if lines < before && !lower {
            return Err(("scrollback_lowers".into(), format!("Every terminal on this host will keep its newest {} lines. Older lines are removed for everyone who uses it.", thousands(lines))));
        }
        if lines != before {
            let by = self.acting(caller)?;
            // (Kept first, so a store that fails changes no terminal. Only a start reads it,
            // so no read of the host gets it ahead of the terminals.)
            self.db.set_meta(KEPT_AS, Some(&lines.to_string())).map_err(|e| e.refusal())?;
            #[cfg(test)]
            self.scrollback_hold.here(&("scrollback".into(), lines.to_string()));
            self.ptys.set_scrollback(lines as usize);
            let _ = self.db.record_audit(caller.user.as_ref(), "daemon_scrollback", "daemon", serde_json::json!({ "lines": lines, "from": before }));
            self.broadcast(ServerPush::ScrollbackChanged { lines });
            self.helm_changed(None);
            let line = format!("set scrollback on this host to {} lines.", thousands(lines));
            for tree in self.db.list_trees().unwrap_or_default() {
                self.person_acted_on_project(&tree.tree_id, &by, &line, serde_json::json!({ "did": "scrollback", "lines": lines }));
            }
        }
        Ok(ResponseData::DaemonStatus(self.daemon_status()))
    }
}

#[cfg(test)]
mod tests {
    use olo_armada_proto::activity::{ActivityKind, ActivityWording};
    use olo_armada_proto::{AgentManifest, CliKind, Request, RpcReply};

    use crate::engine::tests::{agent_caller, ask, person, project, test_engine};

    use super::*;

    fn status(reply: &RpcReply) -> Option<u32> {
        match &reply.data {
            Some(ResponseData::DaemonStatus(status)) => status.scrollback_lines,
            _ => None,
        }
    }

    /// A person sets the host's scrollback: every terminal is given it, it is kept for the
    /// daemon's next start, and each project's People says who set it. Asked for fewer
    /// lines, it is refused until the person has been asked (the older lines of every
    /// terminal go at once), and it is refused an agent and a number out of range.
    #[test]
    fn a_person_sets_the_hosts_scrollback_and_it_is_kept() {
        let (eng, dir) = test_engine();
        project(&eng, "docs");
        let dana = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..person("dana") };
        let set = |lines, lower| ask(&eng, &dana, Request::DaemonScrollback { lines, lower });
        assert_eq!(status(&ask(&eng, &dana, Request::DaemonStatus)), Some(10_000), "a host nobody has set");

        assert_eq!(status(&set(25_000, false)), Some(25_000));
        assert_eq!(eng.ptys.scrollback(), 25_000, "its terminals weren't given it");
        let refused = set(10_000, false);
        assert_eq!(refused.error_code.as_deref(), Some("scrollback_lowers"));
        assert_eq!(eng.ptys.scrollback(), 25_000, "lowered unasked");
        for lines in [9_999, 50_001] {
            assert_eq!(set(lines, true).error_code.as_deref(), Some("scrollback_out_of_range"));
        }
        let lead = AgentManifest::minimal("t", "lead", CliKind::Command, "/var/tmp");
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest: lead, start_now: false }).ok);
        let agent = agent_caller(&eng, "t", "lead");
        assert_eq!(ask(&eng, &agent, Request::DaemonScrollback { lines: 50_000, lower: false }).error_code.as_deref(), Some("scrollback_is_a_persons"));
        assert_eq!(status(&set(32_000, true)), Some(32_000));
        assert_eq!(status(&set(32_000, false)), Some(32_000), "the same again was refused");

        for tree in ["t", "docs"] {
            let reply = ask(
                &eng,
                &dana,
                Request::ActivityList { tree_id: tree.into(), kinds: vec![ActivityKind::People], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false },
            );
            let Some(ResponseData::Activity(page)) = reply.data else { panic!("no page for {tree}") };
            let said: Vec<_> = page.items.iter().map(|i| (i.line.as_str(), i.wording.as_deref())).collect();
            assert_eq!(
                said,
                [
                    ("dana set scrollback on this host to 32,000 lines.", Some(&ActivityWording::SetScrollback { lines: 32_000 })),
                    ("dana set scrollback on this host to 25,000 lines.", Some(&ActivityWording::SetScrollback { lines: 25_000 })),
                ],
                "{tree}'s People"
            );
        }

        crate::engine::tests::ended(eng);
        let again = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        assert_eq!(again.ptys.scrollback(), 32_000, "a start after forgot the host's choice");
        assert_eq!(status(&ask(&again, &dana, Request::DaemonStatus)), Some(32_000));
    }

    /// Two people change the host's scrollback at once: one raising it to 50,000 is held
    /// between its store and its terminals while the other asks for 25,000 unasked. The
    /// second waits for the first to end, is weighed against 50,000 and refused as fewer,
    /// and the store, the terminals and the host's pushes all say 50,000. (Weighed against
    /// the 10,000 it read first, it went through while the first was held: the host lowered
    /// with nobody asked, the store kept 25,000 and the terminals 50,000, and a start after
    /// came up on another number.)
    #[test]
    fn two_changes_at_once_leave_the_host_one_number() {
        let (eng, _dir) = test_engine();
        let pushes = eng.subscribe_push();
        let (told, heard) = std::sync::mpsc::channel();
        *eng.scrollback_waits.lock().unwrap() = Some(told.clone());
        let set =
            |eng: &std::sync::Arc<ArmadaEngine>, lines, lower| ask(eng, &CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..person("dana") }, Request::DaemonScrollback { lines, lower });
        eng.scrollback_hold.hold(("scrollback".into(), "50000".into()));
        let raising = {
            let eng = eng.clone();
            std::thread::spawn(move || status(&set(&eng, 50_000, false)))
        };
        assert!(eng.scrollback_hold.reached(30), "the raise never came to its terminals");
        let lowering = {
            let eng = eng.clone();
            std::thread::spawn(move || {
                let code = set(&eng, 25_000, false).error_code;
                let _ = told.send("ended");
                code
            })
        };
        // (The second either waits for the first, or ends while the first is held.)
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);
        let first = heard.recv_timeout(HANG_GUARD).expect("the second change neither waited nor ended (hang guard)");
        eng.scrollback_hold.let_go();
        assert_eq!(raising.join().unwrap(), Some(50_000));
        assert_eq!(lowering.join().unwrap().as_deref(), Some("scrollback_lowers"), "fewer lines went through unasked");
        assert_eq!(first, "waiting", "the second change ended while the first was held");
        assert_eq!((kept(&eng.db), eng.ptys.scrollback()), (50_000, 50_000), "the store and the terminals");
        let said: Vec<u32> = pushes.try_iter().filter_map(|push| if let ServerPush::ScrollbackChanged { lines } = push { Some(lines) } else { None }).collect();
        assert_eq!(said, [50_000], "the host's pushes");
    }
}
