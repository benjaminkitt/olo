//! Copying a secret (a password, a one-time code): marked for clipboard
//! managers to leave alone (`x-kde-passwordManagerHint: secret`, which
//! KDE's and others honour), and taken off the clipboard again after a
//! while unless something else was copied since.

use std::{
    io,
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use olo_interface::{ClipboardItem, clipboard};
use olo_protocol::PasswordsSecurity;

/// Puts `text` on the clipboard as a secret, for `clear_after` from now
/// (from any thread), and tells `then` how it went, once.
///
/// The display takes a copy only from the program with the keyboard, and
/// answers on a thread of its own: say that a secret was copied only from
/// `then`. An error is the reason to show. What was on the clipboard is still
/// there then, with the time it had left. It is also an error if nothing
/// could be started to take the secret off again, and only then is `then`
/// called inline. Else it runs on the display thread, or on another where that
/// has ended, which may be before this returns. Have it send a message, and
/// wait for nothing.
pub fn secret(text: &str, clear_after: Duration, then: impl FnOnce(io::Result<()>) + Send + 'static) {
    put(text, Some(clear_after), then);
}

/// [`secret`] for the time chosen in Preferences ▸ Security, asked of
/// app_server on a thread of its own once the display has taken the copy, so
/// neither a press of Copy nor another secret's time waits for the answer (90
/// seconds, the setting's default, where there is none). For a program that
/// doesn't follow the setting itself.
pub fn secret_for_chosen_time(text: &str, then: impl FnOnce(io::Result<()>) + Send + 'static) {
    put(text, None, then);
}

/// Puts `text`, which is no secret, on the clipboard and tells `then` how it
/// went, as [`secret`] does.
pub fn plain(text: String, then: impl FnOnce(io::Result<()>) + Send + 'static) {
    clipboard::write_then(ClipboardItem::new_string(text), move |taken| then(told(taken)));
}

fn told(taken: bool) -> io::Result<()> {
    if taken { Ok(()) } else { Err(io::Error::other(crate::words::tr("another app was in use"))) }
}

/// The secrets copied that may be on the clipboard, in the order they were
/// copied, and whether a thread waits to take them off. One thread waits for
/// them all, each with a time of its own: there are more than one only until
/// the display has answered for the last, and one it doesn't take leaves the
/// one before it there.
struct Expiry {
    copied: Vec<Copied>,
    /// How many were copied: the last one's number.
    copies: u64,
    waiting: bool,
}

struct Copied {
    number: u64,
    copy: clipboard::WriteId,
    at: Instant,
    /// None until app_server has said it.
    clear_after: Option<Duration>,
    /// The display took it.
    taken: bool,
}

static EXPIRY: Mutex<Expiry> = Mutex::new(Expiry { copied: Vec::new(), copies: 0, waiting: false });
/// The secrets copied have changed.
static CHANGED: Condvar = Condvar::new();

fn expiry() -> MutexGuard<'static, Expiry> {
    EXPIRY.lock().unwrap_or_else(|e| e.into_inner())
}

fn put(text: &str, clear_after: Option<Duration>, then: impl FnOnce(io::Result<()>) + Send + 'static) {
    let item = ClipboardItem::new_string(text.to_owned()).and_data("x-kde-passwordManagerHint", &b"secret"[..]);
    let mut expiry = expiry();
    // (What takes it off comes first: a secret nothing would take off
    // stayed for as long as the program ran.)
    if !expiry.waiting {
        if let Err(e) = spawn(wait) {
            drop(expiry);
            return then(Err(e));
        }
        expiry.waiting = true;
    }
    expiry.copies += 1;
    let number = expiry.copies;
    // (Asked of the display before another secret has a number, so they are
    // answered in the order of their numbers. No answer comes in the call.)
    let copy = clipboard::write_then(item, move |taken| {
        answered(number, taken);
        then(told(taken));
    });
    expiry.copied.push(Copied { number, copy, at: Instant::now(), clear_after, taken: false });
}

/// The display took secret `number`, which is on the clipboard in place of
/// those before it, or didn't, and they are there as they were.
fn answered(number: u64, taken: bool) {
    let mut asks = false;
    expiry().copied.retain_mut(|c| {
        if c.number == number {
            c.taken = taken;
            asks = taken && c.clear_after.is_none();
            return taken;
        }
        !taken || c.number > number
    });
    CHANGED.notify_one();
    if asks && spawn(move || stays_for(number, crate::settings::current().map(|s| s.security.passwords))).is_err() {
        stays_for(number, None);
    }
}

/// Secret `number` stays for the time `chosen` in Preferences ▸ Security.
fn stays_for(number: u64, chosen: Option<PasswordsSecurity>) {
    let seconds = chosen.unwrap_or_default().clear_seconds.max(1);
    if let Some(copied) = expiry().copied.iter_mut().find(|c| c.number == number) {
        copied.clear_after = Some(Duration::from_secs(u64::from(seconds)));
    }
    CHANGED.notify_one();
}

/// Takes each secret off when its time is up, and ends with the last.
/// (Nothing is asked of another program here: a secret stayed on past its
/// time while app_server was slow to say another's.)
fn wait() {
    let mut expiry = expiry();
    while !expiry.copied.is_empty() {
        // The one on the clipboard, by what the display has answered. While
        // it hasn't for a later one, that may be there by now, and may be the
        // same text: neither is taken off before the answer comes.
        let sole = expiry.copied.len() == 1;
        let due = expiry.copied.first().filter(|c| c.taken && sole).and_then(|c| {
            // (From when it was copied: the answers may have taken seconds.)
            Some((c.clear_after?.saturating_sub(c.at.elapsed()), c.copy))
        });
        expiry = match due {
            Some((left, copy)) if left.is_zero() => {
                copy.withdraw();
                expiry.copied.clear();
                expiry
            }
            Some((left, _)) => CHANGED.wait_timeout(expiry, left).unwrap_or_else(|e| e.into_inner()).0,
            None => CHANGED.wait(expiry).unwrap_or_else(|e| e.into_inner()),
        };
    }
    expiry.waiting = false;
}

fn spawn(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    #[cfg(test)]
    if NO_THREADS.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    std::thread::Builder::new().name("secret copied".into()).spawn(work).map(drop)
}

/// No thread can be started, as when the system has no more to give (for
/// a test in a program of its own).
#[cfg(test)]
pub(crate) static NO_THREADS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::lint::{DRAWN_GUARD, Lint, own_program_with};

    /// Waits until `text`, which is on the clipboard, has been taken off.
    fn taken_off(text: &str, what: &str) {
        let deadline = Instant::now() + DRAWN_GUARD;
        loop {
            let (tx, rx) = mpsc::channel();
            clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
            let Some(there) = rx.recv_timeout(DRAWN_GUARD).unwrap() else { return };
            assert_eq!(there, text);
            assert!(Instant::now() < deadline, "{what}, the secret before it is still on the clipboard");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// (Fault: app_server was asked how long a secret stays before it had
    /// taken it, and one it refused held up the time of the one still there
    /// until the answer came, for up to 3 seconds.)
    #[test]
    fn a_refused_copy_asks_app_server_nothing() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = crate::test_dir::new("copy-");
        let ended = own_program_with("copy::tests::a_refused_copy_asks_app_server_nothing", |c| {
            c.env("OLO_SOCKET", dir.path().join("display"));
        });
        if ended.is_some() {
            return;
        }
        let _lint = Lint::new();
        // Takes what each caller asks first, in the order they called, and
        // never answers.
        let (tx, asked) = mpsc::channel();
        let socket = olo_protocol::socket_path().unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut callers = Vec::new();
            for caller in listener.incoming().flatten() {
                let mut caller = BufReader::new(caller);
                let mut line = String::new();
                caller.read_line(&mut line).unwrap();
                tx.send(line.trim_end().to_owned()).unwrap();
                callers.push(caller);
            }
        });
        // Whether the display took it, once it has answered.
        let put = |text: &str, clear_after| {
            let (tx, rx) = mpsc::channel();
            super::put(text, clear_after, move |went| tx.send(went.is_ok()).unwrap());
            move || rx.recv_timeout(DRAWN_GUARD).unwrap()
        };
        let time = Duration::from_secs(1);
        assert!(put("made-up-1", Some(time))());
        // Its time is up by when the display, held here, refuses the next.
        clipboard::headless_refuse(true);
        let (go_on, held) = mpsc::channel::<()>();
        clipboard::paste_item(move |_| _ = held.recv());
        let refused = put("made-up-2", None);
        std::thread::sleep(time);
        drop(go_on);
        assert!(!refused());
        taken_off("made-up-1", "after a refused copy");
        // A call of the test's own is the first there is.
        UnixStream::connect(socket).unwrap().write_all(b"the test\n").unwrap();
        assert_eq!(asked.recv_timeout(DRAWN_GUARD).unwrap(), "the test", "app_server was asked how long a refused copy stays");
        // One the display takes is asked about.
        clipboard::headless_refuse(false);
        assert!(put("made-up-3", None)());
        assert_eq!(asked.recv_timeout(DRAWN_GUARD).unwrap(), serde_json::to_string(&olo_protocol::Request::GetSettings).unwrap());
    }

    /// (Faults: one copied as the program's display ended was never answered.
    /// Then it was, but inside the call, where copying again waited for ever.
    /// A paste asked for then was never answered.)
    #[test]
    fn with_the_display_gone_a_copy_is_refused_and_a_paste_gives_nothing() {
        if own_program_with("copy::tests::with_the_display_gone_a_copy_is_refused_and_a_paste_gives_nothing", |_| ()).is_some() {
            return;
        }
        crate::lint::program_that_ends(|_| crate::quit()).recv_timeout(DRAWN_GUARD).unwrap();
        let hour = Duration::from_secs(3600);
        let caller = std::thread::current().id();
        let (tx, rx) = mpsc::channel();
        let (first, again, pasted) = (tx.clone(), tx.clone(), tx);
        secret("made-up-1", hour, move |went| {
            let inside = std::thread::current().id() == caller;
            let answer = if went.is_ok() { "taken" } else { "refused" };
            first.send(if inside { "answered in the call" } else { answer }).unwrap();
            if !inside {
                secret("made-up-2", hour, move |went| again.send(if went.is_ok() { "taken again" } else { "refused again" }).unwrap());
            }
        });
        let next = || rx.recv_timeout(DRAWN_GUARD).unwrap_or("nothing");
        assert_eq!(next(), "refused");
        assert_eq!(next(), "refused again");
        clipboard::paste_item(move |item| pasted.send(if item.is_some() { "pasted" } else { "nothing to paste" }).unwrap());
        assert_eq!(next(), "nothing to paste", "whoever pastes is told nothing");
    }

    /// (Fault: there was one time to wait for, the last copy's: one the
    /// display refused put its own in place of that of the secret still on
    /// the clipboard, which stayed there past its time.)
    #[test]
    fn a_secret_leaves_the_clipboard_on_time_after_a_refused_copy() {
        if own_program_with("copy::tests::a_secret_leaves_the_clipboard_on_time_after_a_refused_copy", |_| ()).is_some() {
            return;
        }
        let _lint = Lint::new();
        // Whether the display took it.
        let put = |text: &str, clear_after| {
            let (tx, rx) = mpsc::channel();
            secret(text, clear_after, move |went| tx.send(went.is_ok()).unwrap());
            rx.recv_timeout(DRAWN_GUARD).unwrap()
        };
        let hour = Duration::from_secs(3600);
        // The refused copy another secret, and the same one again.
        for refused in ["made-up-2", "made-up-1"] {
            clipboard::headless_refuse(false);
            assert!(put("made-up-1", Duration::from_secs(1)));
            clipboard::headless_refuse(true);
            assert!(!put(refused, hour));
            taken_off("made-up-1", &format!("after {refused:?} was refused"));
        }
    }
}
