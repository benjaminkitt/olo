//! How long a question of PAM's waits at the lock and login screens: a
//! computer left at "Verification code:" is one its password was typed on,
//! and goes back to asking for it.

use std::{
    cell::Cell,
    io,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// How long after the last key. (Long enough to find a phone, or for a text
/// message to come.)
pub const PATIENCE: Duration = Duration::from_secs(120);

/// The kernel's clock that goes on while the computer sleeps, so a laptop
/// closed at a question asks for the password when it is opened. (`Instant`
/// and the looper's timers stop for as long as it sleeps.)
const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

/// A wait, told by [`CLOCK`] whenever it is asked about, and by a timer that
/// calls back as it ends. Nothing runs until then. A key can come before the
/// call does (the computer has woken from sleep), so ask first whether it
/// `is_over`.
pub struct Wait {
    patience: Duration,
    /// When it began. None: nothing waits.
    began: Cell<Option<Duration>>,
    /// None, or one that `failed`: the program's looper has to wake it
    /// ([`Wait::wakes_in`]).
    timer: Option<Arc<OwnedFd>>,
    failed: Arc<AtomicBool>,
    /// The looper has been asked to, and hasn't yet.
    sleeps: Cell<bool>,
}

/// A wait of [`PATIENCE`], whose end calls `over` or, where there is no
/// descriptor or thread left for a timer, is the program's to look for
/// ([`Wait::wakes_in`]).
pub fn wait(over: impl Fn() + Send + 'static) -> Wait {
    Wait::new(PATIENCE, over).unwrap_or_else(|e| {
        tracing::warn!("a question waits by the program's own clock, which stops as the computer sleeps: {e}");
        Wait::without_timer(PATIENCE)
    })
}

impl Wait {
    /// `over` is called on a thread of its own each time a wait of
    /// `patience` is over, for as long as the program runs.
    pub fn new(patience: Duration, over: impl Fn() + Send + 'static) -> io::Result<Wait> {
        // SAFETY: timerfd_create makes a descriptor, owned from here on.
        let fd = unsafe { libc::timerfd_create(CLOCK, libc::TFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor it made.
        let timer = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        let wait = Wait { timer: Some(timer.clone()), ..Wait::without_timer(patience) };
        let failed = wait.failed.clone();
        std::thread::Builder::new().name("unanswered".into()).spawn(move || {
            let mut times = [0u8; 8];
            loop {
                // SAFETY: our own timer, and room for the count it reads.
                match unsafe { libc::read(timer.as_raw_fd(), times.as_mut_ptr().cast(), times.len()) } {
                    8 => over(),
                    _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                    // (The program looks again, and its looper waits.)
                    _ => {
                        failed.store(true, Ordering::Relaxed);
                        return over();
                    }
                }
            }
        })?;
        Ok(wait)
    }

    /// One that the program's looper wakes ([`Wait::wakes_in`]).
    pub fn without_timer(patience: Duration) -> Wait {
        Wait { patience, began: Cell::new(None), timer: None, failed: Default::default(), sleeps: Cell::new(false) }
    }

    /// The wait begins, or begins again.
    pub fn begin(&self) {
        // (Before the timer: it is over by the time that one calls.)
        self.began.set(Some(now()));
        self.set(self.patience);
    }

    pub fn stop(&self) {
        self.began.set(None);
        self.set(Duration::ZERO);
    }

    /// Whether the wait is over. (It may have begun again since `over` was
    /// called. One that was stopped is never over.)
    pub fn is_over(&self) -> bool {
        self.left().is_some_and(|left| left.is_zero())
    }

    fn left(&self) -> Option<Duration> {
        self.began.get().map(|began| self.patience.saturating_sub(now().saturating_sub(began)))
    }

    /// How long till the program's looper is to say that the wait is over,
    /// where no timer does: ask after each message. None while the looper
    /// has yet to say so of an earlier wait ([`Wait::woken`]).
    pub fn wakes_in(&self) -> Option<Duration> {
        let timed = self.timer.is_some() && !self.failed.load(Ordering::Relaxed);
        let left = self.left().filter(|_| !timed && !self.sleeps.get())?;
        self.sleeps.set(true);
        Some(left)
    }

    /// The timer or the looper says that the wait is over: whether it is.
    pub fn woken(&self) -> bool {
        self.sleeps.set(false);
        self.is_over()
    }

    fn set(&self, after: Duration) {
        let Some(timer) = &self.timer else { return };
        let at = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec { tv_sec: after.as_secs() as libc::time_t, tv_nsec: after.subsec_nanos() as libc::c_long },
        };
        // SAFETY: our own timer, and a valid itimerspec.
        if unsafe { libc::timerfd_settime(timer.as_raw_fd(), 0, &at, std::ptr::null_mut()) } != 0 {
            self.failed.store(true, Ordering::Relaxed);
        }
    }
}

fn now() -> Duration {
    let mut at = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: room for the time. (It can't fail: Linux has had this clock since 2.6.39.)
    unsafe { libc::clock_gettime(CLOCK, &mut at) };
    Duration::new(at.tv_sec as u64, at.tv_nsec as u32)
}

/// The time asleep counts. (A test can't put the computer to sleep. The
/// kernel says which clock the timer runs by, and 7 is the one that goes on.)
#[cfg(test)]
#[test]
fn it_goes_on_while_the_computer_sleeps() {
    let (told, tells) = std::sync::mpsc::channel();
    let wait = Wait::new(Duration::from_nanos(1), move || _ = told.send(())).unwrap();
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", wait.timer.as_ref().unwrap().as_raw_fd())).unwrap();
    assert!(info.lines().any(|line| line.split_whitespace().eq(["clockid:", "7"])), "{info}");
    wait.begin();
    tells.recv_timeout(Duration::from_secs(75)).expect("the wait never ended");
    assert!(wait.is_over());
}

/// Where the kernel refuses to arm the timer, the program's looper times the
/// wait. (The kernel refuses /dev/null, put in the timer's place.)
#[cfg(test)]
#[test]
fn a_timer_that_fails_leaves_the_wait_to_the_looper() {
    let wait = Wait::new(Duration::from_secs(75), || {}).unwrap();
    wait.begin();
    assert_eq!(wait.wakes_in(), None, "woken twice");
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: two open descriptors.
    assert!(unsafe { libc::dup2(null.as_raw_fd(), wait.timer.as_ref().unwrap().as_raw_fd()) } >= 0);
    wait.begin();
    assert!(wait.wakes_in().is_some(), "nothing would end the wait");
}
