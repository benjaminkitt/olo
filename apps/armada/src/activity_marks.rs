//! A person's marks on Activity's items on their way to their hosts (Mark as Read or Unread,
//! Archive, Unarchive). Those of one project go one at a time, in the order they were made,
//! each over the connection it was made on. They are sent apart from the window that made
//! them: it may close with some still to send, and the app ends with its last window. `main`
//! waits for them then ([`finish`]), and so does an upgrade of the app ([`hold_upgrade`]),
//! each for [`MOST`] at most: what is still to send by then is never sent. Once an upgrade
//! has nothing more to wait for, no mark is taken ([`UnderWay::begin`]) unless it fails.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use olo_armada_proto::activity::{ACTIVITY_REACH, PinCounted};
use olo_armada_proto::{Request, ResponseData};

use crate::transport::ArmadaConn;

/// The items marked are of this host (as `ArmadaApp::host_key` says it) and this project.
pub(crate) type Of = (String, String);

/// How long the app's end, or its upgrade, waits for the marks still on their way. (A test's
/// wait never ends by it.)
pub(crate) const MOST: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });

/// Marks to put on events `seqs` of one project, over `conn`, and on its pins' counted changes
/// as far as `counted_to`: what the person had been shown of them.
pub(crate) struct Mark {
    pub conn: Arc<ArmadaConn>,
    pub seqs: Vec<u64>,
    pub counted_to: Vec<PinCounted>,
    pub seen: Option<bool>,
    pub archived: Option<bool>,
    pub unread: Option<bool>,
    pub under_way: UnderWay,
}

/// Why a mark wasn't put on, and whether that is that no answer came from its host.
struct NotPut {
    why: String,
    unanswered: bool,
}

impl Mark {
    /// Put on the host, no more at once than it takes.
    fn put(&self, tree: &str) -> Result<(), NotPut> {
        self.seqs.chunks(ACTIVITY_REACH).try_for_each(|seqs| {
            // (Said to be lost by the log, none is sent after that.)
            if self.under_way.given_up_on() {
                return Err(NotPut { why: olo_kit::tr!("The host didn’t answer").to_owned(), unanswered: false });
            }
            let request =
                Request::ActivityMark { tree_id: tree.to_owned(), seqs: seqs.to_vec(), seen: self.seen, archived: self.archived, counted_to: Some(self.counted_to.clone()), unread: self.unread };
            let said = |why: &str| olo_kit_base::words::of_said(why).to_string();
            let reply = self.conn.call_reply(request).map_err(|e| NotPut { why: said(&e), unanswered: true })?;
            match reply.data {
                _ if !reply.ok => Err(NotPut { why: said(reply.error.as_deref().unwrap_or(olo_kit::en!("daemon error"))), unanswered: false }),
                None | Some(ResponseData::Ok) => Ok(()),
                Some(_) => Err(NotPut { why: olo_kit::tr!("The host’s answer wasn’t understood.").to_owned(), unanswered: false }),
            }
        })
    }
}

/// What is told of a mark once its host has answered, or can't.
type Answered = Box<dyn FnOnce(Result<(), String>) + Send>;

/// Each project's marks not sent yet, in the order they were made.
type Waiting = HashMap<Of, VecDeque<(Mark, Answered)>>;

/// The marks a window's person made and their hosts haven't answered. A project is in it for
/// as long as its marks are being sent.
#[derive(Clone, Default)]
pub(crate) struct Marks(Arc<Mutex<Waiting>>);

impl Marks {
    /// `mark` sent after those of project `of` made before it; then `answered` is told.
    pub(crate) fn put(&self, of: Of, mark: Mark, answered: impl FnOnce(Result<(), String>) + Send + 'static) {
        let next = (mark, Box::new(answered) as Answered);
        let mut waiting = self.waiting();
        if let Some(marks) = waiting.get_mut(&of) {
            marks.push_back(next);
            return;
        }
        waiting.insert(of.clone(), VecDeque::from([next]));
        drop(waiting);
        let (marks, project) = (self.clone(), of.clone());
        let started = std::thread::Builder::new().name("armada-marks".into()).spawn(move || marks.send(&project));
        if let Err(why) = started {
            for (_, answered) in self.waiting().remove(&of).into_iter().flatten() {
                answered(Err(why.to_string()));
            }
        }
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Project `of`'s marks sent, the first, then each after it, till there are none.
    fn send(&self, of: &Of) {
        loop {
            let (mark, answered) = {
                let mut waiting = self.waiting();
                let Some(next) = waiting.get_mut(of).and_then(VecDeque::pop_front) else {
                    waiting.remove(of);
                    return;
                };
                next
            };
            match mark.put(&of.1) {
                Ok(()) => answered(Ok(())),
                Err(NotPut { why, unanswered }) => {
                    answered(Err(why.clone()));
                    // (The app is ending and nothing answers: the rest over that connection
                    // would each wait as long.)
                    if unanswered && sending().awaited > 0 {
                        let mut waiting = self.waiting();
                        let Some(marks) = waiting.get_mut(of) else { continue };
                        let (gone, left): (VecDeque<_>, VecDeque<_>) = std::mem::take(marks).into_iter().partition(|(m, _)| Arc::ptr_eq(&m.conn, &mark.conn));
                        *marks = left;
                        drop(waiting);
                        gone.into_iter().for_each(|(_, answered)| answered(Err(why.clone())));
                    }
                }
            }
        }
    }
}

/// Events `seqs` of `tree` marked seen as the person looks at them, at once: the host leaves
/// what they keep unread as it is. To be run by a worker, `under_way` begun as it is asked.
pub(crate) fn looked(conn: Arc<ArmadaConn>, tree: &str, seqs: Vec<u64>, counted_to: Vec<PinCounted>, under_way: UnderWay) -> Result<(), String> {
    Mark { conn, seqs, counted_to, seen: Some(true), archived: None, unread: None, under_way }.put(tree).map_err(|e| e.why)
}

/// What is being sent now, by every window, and who waits for it.
struct Sending {
    under_way: usize,
    /// How many times the last of them was answered.
    ended: u64,
    /// How many wait for those on their way now to end: the app's end, its upgrade. None as
    /// soon as the last is answered or a wait gives up, whenever its thread looks again.
    awaited: usize,
    /// How many waits for it have given up.
    given_up: u64,
    /// Only an upgrade can close admission. A move can ask whether the app is busy.
    upgrade_due: bool,
    /// The app is about to be replaced by its new version: no mark is taken.
    closed: bool,
}

static SENDING: Mutex<Sending> = Mutex::new(Sending { under_way: 0, ended: 0, awaited: 0, given_up: 0, upgrade_due: false, closed: false });
static SENT: Condvar = Condvar::new();

fn sending() -> MutexGuard<'static, Sending> {
    SENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks on their way, till it is dropped.
pub(crate) struct UnderWay {
    /// How many waits had given up as it was begun.
    given_up: u64,
}

impl UnderWay {
    /// Begun before anything the window shows is changed for the marks. None while an
    /// upgrade replaces the app: marks taken then would go with it, so there are none, and
    /// their items stay as their host has them, for the new version to show.
    pub(crate) fn begin() -> Option<UnderWay> {
        let mut now = sending();
        if now.closed {
            return None;
        }
        now.under_way += 1;
        Some(UnderWay { given_up: now.given_up })
    }

    /// Whether a wait for them has given up since.
    fn given_up_on(&self) -> bool {
        sending().given_up > self.given_up
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        let mut sending = sending();
        sending.under_way -= 1;
        if sending.under_way == 0 {
            sending.ended += 1;
            sending.awaited = 0;
            drop(sending);
            SENT.notify_all();
            olo_kit::upgrade_may_be_free();
        }
    }
}

/// Waits till every mark on its way is answered, `most` at most: as the app ends, its last
/// window gone. Whether they all were; the log says where they weren't, and what wasn't
/// sent by then isn't sent after.
pub(crate) fn finish(most: Duration) -> bool {
    let wait = Wait::begin(&mut sending(), false);
    wait.till(most)
}

/// A wait for the marks on their way as it begins, and those made before they are answered:
/// over once none is left, whatever is made after that. (An upgrade goes on by then, and may
/// have failed before the thread that waits for it looks again.)
#[derive(Clone, Copy)]
struct Wait {
    /// [`Sending::ended`] as it began.
    ended: u64,
    /// For an upgrade: given up, that goes on at once, and no more marks are taken for it to
    /// lose.
    upgrading: bool,
}

impl Wait {
    fn begin(now: &mut Sending, upgrading: bool) -> Wait {
        now.awaited += 1;
        Wait { ended: now.ended, upgrading }
    }

    /// Whether they were all answered, waiting `most` at most.
    fn till(self, most: Duration) -> bool {
        let on_their_way = |s: &Sending| s.under_way > 0 && s.ended == self.ended;
        let (mut now, _) = SENT.wait_timeout_while(sending(), most, |s| on_their_way(s)).unwrap_or_else(|e| e.into_inner());
        let all = !on_their_way(&now);
        // (Counted no more already, where they were answered.)
        if now.ended == self.ended {
            now.awaited -= 1;
        }
        if !all {
            now.given_up += 1;
            now.closed |= self.upgrading;
            tracing::warn!("Activity: a host didn't answer the marks put on its items in {} s, and those not sent yet are lost", most.as_secs());
        }
        all
    }
}

pub(crate) fn upgrade_due() {
    sending().upgrade_due = true;
}

/// Whether an upgrade of the app is to wait for the marks on their way
/// (`olo_kit::upgrade_waits_while`): till they are answered, or for [`MOST`]. It is told at
/// once of either. Where it needn't, it goes on to save the windows and replace the app, and
/// no mark is taken from then on, unless that fails ([`upgrade_failed`]).
pub(crate) fn hold_upgrade() -> bool {
    let mut now = sending();
    if !now.upgrade_due {
        return now.under_way != 0;
    }
    now.closed |= now.under_way == 0;
    if now.closed {
        return false;
    }
    if now.awaited == 0 {
        let wait = Wait::begin(&mut now, true);
        drop(now);
        let waits = std::thread::Builder::new().name("armada-marks-wait".into()).spawn(move || {
            wait.till(MOST);
            olo_kit::upgrade_may_be_free();
        });
        if waits.is_err() {
            wait.till(MOST);
        }
    }
    true
}

/// The app wasn't replaced by its new version (`olo_kit::on_upgrade_failed`): marks are taken
/// again.
pub(crate) fn upgrade_failed() {
    let mut now = sending();
    now.upgrade_due = false;
    now.closed = false;
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::activity_tab::tests::{Held, file_control_conn, hold, let_go};
    use crate::projects::test_host::{WAIT, serve};

    fn of() -> Of {
        ("a".into(), "t".into())
    }

    fn mark(conn: &Arc<ArmadaConn>, seq: u64) -> Mark {
        let under_way = UnderWay::begin().expect("marks are taken");
        Mark { conn: conn.clone(), seqs: vec![seq], counted_to: Vec::new(), seen: Some(true), archived: Some(true), unread: None, under_way }
    }

    /// Has marks taken again as a test ends that stopped them, for the ones after it.
    pub(crate) struct Reopens;

    impl Drop for Reopens {
        fn drop(&mut self) {
            upgrade_failed();
        }
    }

    /// The app's end and its upgrade wait for the marks still on their way, and for no longer
    /// than that. (Fault: the process was gone with the last window or replaced by the new
    /// build, and what it hadn't sent with it.)
    #[test]
    fn the_apps_end_and_its_upgrade_wait_for_the_marks_on_their_way() {
        let (_lint, _reopens) = (olo_kit::lint::Lint::new(), Reopens);
        assert!(finish(WAIT), "marks of a test before this one");
        let dir = crate::test_dir::TestDir::new("activity-marks-end");
        let (sock, held) = (dir.join("d.sock"), Held::default());
        let (came, comes) = mpsc::channel();
        let came = Mutex::new(came);
        let holds = held.clone();
        let _asked = serve(&sock, move |request| {
            if let Request::ActivityMark { seqs, .. } = request {
                came.lock().unwrap().send(seqs.clone()).unwrap();
                let_go(&holds);
            }
            Ok(ResponseData::Ok)
        });
        hold(&held, true);
        let (conn, marks) = (file_control_conn(sock), Marks::default());
        // A move can fail after its idle check, or be refused while the
        // first mark is out. Either way the next mark must reach the host.
        assert!(!crate::upgrade_busy(), "nothing is on its way yet");
        marks.put(of(), mark(&conn, 1), |_| ());
        assert_eq!(comes.recv_timeout(WAIT).unwrap(), [1]);
        let refused_move = crate::upgrade_busy();
        marks.put(of(), mark(&conn, 2), |_| ());
        upgrade_due();
        let waits = crate::upgrade_busy();
        std::thread::scope(|s| {
            let ends = s.spawn(|| finish(WAIT));
            hold(&held, false);
            assert!(ends.join().unwrap(), "the end of the app gave up on its marks");
        });
        assert_eq!(comes.try_iter().collect::<Vec<_>>(), [[2]], "not on the host as the app ended");
        assert!(refused_move, "a move would lose the first mark");
        assert!(waits, "an upgrade went on over marks not sent");
        assert!(!crate::upgrade_busy(), "nothing is on its way");
        assert!(UnderWay::begin().is_none(), "a new mark could be lost during replacement");
        upgrade_failed();
        assert!(UnderWay::begin().is_some(), "a failed replacement kept marks closed");
    }

    /// Once a host that doesn't answer is found so as the app ends, nothing more is asked of
    /// it: what else was for it is told it failed, and the app ends. (Fault: each mark left
    /// would wait as long for an answer as the first, and the end of the app for them all.)
    #[test]
    fn a_host_gone_as_the_app_ends_is_asked_once() {
        let _lint = olo_kit::lint::Lint::new();
        assert!(finish(WAIT), "marks of a test before this one");
        let dir = crate::test_dir::TestDir::new("activity-marks-gone");
        let (sock, held) = (dir.join("d.sock"), Held::default());
        let (came, comes) = mpsc::channel();
        let came = Mutex::new(came);
        let holds = held.clone();
        // (It takes the mark and hangs up: its thread ends there, saying nothing.)
        let _asked = serve(&sock, move |_| {
            came.lock().unwrap().send(()).unwrap();
            let_go(&holds);
            std::panic::resume_unwind(Box::new(()))
        });
        hold(&held, true);
        let (conn, marks) = (file_control_conn(sock), Marks::default());
        let (told, tells) = mpsc::channel();
        for seq in [1, 2, 3] {
            let told = told.clone();
            marks.put(of(), mark(&conn, seq), move |answer| told.send((seq, answer.is_ok())).unwrap());
        }
        comes.recv_timeout(WAIT).unwrap();
        std::thread::scope(|s| {
            let ends = s.spawn(|| finish(WAIT));
            let until = std::time::Instant::now() + WAIT;
            while sending().awaited == 0 {
                assert!(std::time::Instant::now() < until, "nothing waits for the marks");
                std::thread::yield_now();
            }
            hold(&held, false);
            assert!(ends.join().unwrap(), "the end of the app gave up on its marks");
        });
        assert_eq!((tells.try_iter().collect::<Vec<_>>(), comes.try_iter().count()), (vec![(1, false), (2, false), (3, false)], 0));
    }

    /// An upgrade that went on once its marks were answered, and failed. The thread that
    /// waited for them hasn't looked again yet: its wait.
    fn failed_upgrade() -> Wait {
        upgrade_due();
        let first = UnderWay::begin().expect("marks are taken");
        let wait = Wait::begin(&mut sending(), true);
        drop(first);
        assert!(!hold_upgrade(), "nothing is on its way");
        upgrade_failed();
        wait
    }

    /// The wait of an upgrade that failed is over with the marks it was for, however late it
    /// looks: marks made since are none of its. (Fault: it went on to those, gave up on them,
    /// and no mark was taken from then on, with no upgrade to fail and end that.)
    #[test]
    fn an_upgrades_wait_ends_with_its_own_marks() {
        let (_lint, _reopens) = (olo_kit::lint::Lint::new(), Reopens);
        assert!(finish(WAIT), "marks of a test before this one");
        let wait = failed_upgrade();
        let since = UnderWay::begin().expect("the upgrade failed: marks are taken");
        let answered = wait.till(Duration::ZERO);
        assert!(UnderWay::begin().is_some(), "no mark is taken, and no upgrade is under way");
        assert!(answered && !since.given_up_on(), "it gave up on a mark made after its own");
    }

    /// A host that hangs up on one mark is asked for the next, though the thread that waited
    /// for an upgrade that failed hasn't looked again yet. (Fault: it was counted as waiting
    /// still, as if the app were ending: the next mark was never sent, and told it failed.)
    #[test]
    fn a_failed_upgrades_wait_loses_no_mark_made_since() {
        let (_lint, _reopens) = (olo_kit::lint::Lint::new(), Reopens);
        assert!(finish(WAIT), "marks of a test before this one");
        let wait = failed_upgrade();
        let dir = crate::test_dir::TestDir::new("activity-marks-failed-upgrade");
        let (sock, held) = (dir.join("d.sock"), Held::default());
        let holds = held.clone();
        let _asked = serve(&sock, move |request| {
            if matches!(request, Request::ActivityMark { seqs, .. } if seqs == &[1]) {
                let_go(&holds);
                std::panic::resume_unwind(Box::new(()));
            }
            Ok(ResponseData::Ok)
        });
        hold(&held, true);
        let (conn, marks) = (file_control_conn(sock), Marks::default());
        let (told, tells) = mpsc::channel();
        for seq in [1, 2] {
            let told = told.clone();
            marks.put(of(), mark(&conn, seq), move |answer| told.send((seq, answer.is_ok())).unwrap());
        }
        hold(&held, false);
        assert_eq!([(); 2].map(|()| tells.recv_timeout(WAIT).unwrap()), [(1, false), (2, true)]);
        assert!(wait.till(Duration::ZERO), "it waits for marks made after its own");
    }

    /// What wasn't sent as the wait for it gave up is never sent, and is told it failed; an
    /// upgrade that gave up goes on, no more marks taken, and those made after it failed are
    /// sent. (Fault: the log said they were lost, and with the app still there they reached the
    /// host after that; and a mark made between the wait's end and the app's was lost.)
    #[test]
    fn marks_given_up_on_are_not_sent_after() {
        let (_lint, _reopens) = (olo_kit::lint::Lint::new(), Reopens);
        assert!(finish(WAIT), "marks of a test before this one");
        let dir = crate::test_dir::TestDir::new("activity-marks-given-up");
        let (sock, held) = (dir.join("d.sock"), Held::default());
        let (came, comes) = mpsc::channel();
        let came = Mutex::new(came);
        let holds = held.clone();
        let _asked = serve(&sock, move |request| {
            if let Request::ActivityMark { seqs, .. } = request {
                came.lock().unwrap().send(seqs.clone()).unwrap();
                let_go(&holds);
            }
            Ok(ResponseData::Ok)
        });
        hold(&held, true);
        let (conn, marks) = (file_control_conn(sock), Marks::default());
        let (told, tells) = mpsc::channel();
        let put = |seq: u64| {
            let told = told.clone();
            marks.put(of(), mark(&conn, seq), move |answer| told.send((seq, answer.is_ok())).unwrap());
        };
        put(1);
        put(2);
        assert_eq!(comes.recv_timeout(WAIT).unwrap(), [1]);
        upgrade_due();
        let wait = Wait::begin(&mut sending(), true);
        assert!(!wait.till(Duration::ZERO), "1 isn't answered");
        assert!(!hold_upgrade(), "the upgrade waits on");
        let taken = UnderWay::begin().is_some();
        assert!(!taken, "a mark is taken for the upgrade to lose");
        upgrade_failed();
        put(3);
        hold(&held, false);
        assert_eq!([(); 3].map(|()| tells.recv_timeout(WAIT).unwrap()), [(1, true), (2, false), (3, true)]);
        assert_eq!(comes.try_iter().collect::<Vec<_>>(), [[3]], "sent after the log said it was lost");
    }
}
