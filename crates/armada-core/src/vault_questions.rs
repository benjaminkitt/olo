//! The Vault service validates a signature and issues a one-use question.
//! Only the agent connection waits. Dropping the sender wakes it on a grant
//! change, a decision or a service disconnect.
use super::Refusal;
use crate::vault_store::VaultAccess;
use olo_armada_proto::{CallerContext, SigningQuestion, now_ms};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

struct Pending {
    tree: String,
    question: SigningQuestion,
    answer: mpsc::Sender<(bool, VaultAccess)>,
    _wake: UnixStream,
}

#[derive(Default)]
struct State {
    pending: Vec<Pending>,
    // Keep a ticket only while a service call can return a new question.
    validating: Vec<(String, String, Weak<()>)>,
}

#[derive(Default)]
pub(crate) struct Questions(Mutex<State>);

pub(crate) fn stale() -> Refusal {
    ("vault_question_closed".into(), "This signing request expired or was cancelled.".into())
}

impl Questions {
    pub(crate) fn validating(&self, tree: &str, item: &str) -> Arc<()> {
        let ticket = Arc::new(());
        let mut state = self.0.lock().unwrap();
        state.validating.retain(|(_, _, t)| t.strong_count() != 0);
        state.validating.push((tree.into(), item.into(), Arc::downgrade(&ticket)));
        ticket
    }

    pub(crate) fn cancel(&self, tree: Option<&str>, items: Option<&[String]>) {
        let mut state = self.0.lock().unwrap();
        let keep = |project: &str, item: &String| tree.is_some_and(|t| t != project) || items.is_some_and(|ids| !ids.contains(item));
        state.validating.retain(|(project, item, t)| t.strong_count() != 0 && keep(project, item));
        state.pending.retain(|p| keep(&p.tree, &p.question.item_id));
    }

    pub(crate) fn list(&self, tree: &str) -> Vec<SigningQuestion> {
        let at = now_ms();
        self.0.lock().unwrap().pending.iter().filter(|p| p.tree == tree && p.question.expires > at).map(|p| p.question.clone()).collect()
    }

    pub(crate) fn visible(&self, mut can_list: impl FnMut(&str) -> bool) -> Vec<(String, SigningQuestion)> {
        // Check project access after releasing the question lock. There are
        // at most 32 live questions, even on a host with many projects.
        let pending: Vec<_> = self.0.lock().unwrap().pending.iter().map(|p| (p.tree.clone(), p.question.clone())).collect();
        pending.into_iter().filter(|(tree, q)| can_list(tree) && q.expires > now_ms()).collect()
    }

    pub(crate) fn answer(&self, tree: &str, id: &str, allow: bool, person: VaultAccess) -> Result<(), Refusal> {
        let mut state = self.0.lock().unwrap();
        let i = state.pending.iter().position(|p| !person.agent && p.tree == tree && p.question.id == id).ok_or_else(stale)?;
        let pending = state.pending.remove(i);
        if pending.question.expires <= now_ms() {
            return Err(stale());
        }
        pending.answer.send((allow, person)).map_err(|_| stale())
    }

    pub(crate) fn wait(&self, tree: &str, q: &SigningQuestion, ticket: Arc<()>, caller: &CallerContext, publish: impl FnOnce()) -> Result<(bool, VaultAccess), Refusal> {
        let (reader, writer) = UnixStream::pair().map_err(|_| stale())?;
        let (answer, received) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(q.expires.saturating_sub(now_ms()).clamp(0, 90_000) as u64);
        {
            let mut state = self.0.lock().unwrap();
            // A revocation can arrive between validation and publication.
            let i = state.validating.iter().position(|(_, _, t)| t.ptr_eq(&Arc::downgrade(&ticket))).ok_or_else(stale)?;
            state.validating.swap_remove(i);
            if state.pending.len() >= 32 || Instant::now() >= deadline {
                return Err(stale());
            }
            state.pending.push(Pending { tree: tree.into(), question: q.clone(), answer, _wake: writer });
        }
        publish();
        // The bridges may half-close after sending their request. Only a
        // full hangup means the caller can no longer receive a signature.
        let mut fds = [libc::pollfd { fd: reader.as_raw_fd(), events: 0, revents: 0 }, libc::pollfd { fd: caller.asker.as_ref().map_or(-1, |socket| socket.0.as_raw_fd()), events: 0, revents: 0 }];
        let result = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            // SAFETY: both descriptors stay open throughout poll. A negative fd is ignored.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, left.as_millis() as i32) };
            if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if ready <= 0 || fds[1].revents != 0 || Instant::now() >= deadline {
                break Err(stale());
            }
            break received.try_recv().map_err(|_| stale());
        };
        self.0.lock().unwrap().pending.retain(|p| p.question.id != q.id);
        result
    }
}
