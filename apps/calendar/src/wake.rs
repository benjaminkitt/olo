//! The window's next midnight or sync, on the same clock as reminders.
//! Kit's wall-clock wait blocks, so the window only sets its deadline.

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use olo_kit::clock::{self, AlarmWaker, Woke};

const IDLE: i64 = 0;
const CLOSED: i64 = -1;

pub(super) struct Alarm {
    deadline: Arc<AtomicI64>,
    wake: AlarmWaker,
}

impl Alarm {
    pub(super) fn new(to: olo_kit::Messenger<crate::Msg>) -> std::io::Result<Self> {
        Self::start(move || to.send(crate::Msg::Wake))
    }

    fn start(tell: impl Fn() -> bool + Send + 'static) -> std::io::Result<Self> {
        let alarm = clock::Alarm::new()?;
        let wake = alarm.waker();
        let deadline = Arc::new(AtomicI64::new(IDLE));
        let next = deadline.clone();
        std::thread::Builder::new().name("calendar-alarm".into()).spawn(move || {
            loop {
                let at = next.load(Ordering::Acquire);
                if at == CLOSED {
                    break;
                }
                // A new deadline or a closed window takes precedence over
                // an old alarm that fell due at the same moment.
                if alarm.wait((at != IDLE).then_some(at)) == Woke::Woken || at == IDLE {
                    continue;
                }
                if next.compare_exchange(at, IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() && !tell() {
                    break;
                }
            }
        })?;
        Ok(Self { deadline, wake })
    }

    pub(super) fn at(&self, unix: i64) {
        if self.deadline.swap(unix, Ordering::AcqRel) != unix {
            self.wake.wake();
        }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        self.at(CLOSED);
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn an_earlier_deadline_wakes_the_window_and_closing_it_ends_the_wait() {
        let (tx, rx) = mpsc::channel();
        let alarm = super::Alarm::start(move || tx.send(()).is_ok()).unwrap();
        let now = jiff::Timestamp::now().as_second();
        alarm.at(now + 900);
        alarm.at(now - 10);
        rx.recv_timeout(Duration::from_secs(5)).expect("the earlier deadline");
        drop(alarm);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
    }
}
