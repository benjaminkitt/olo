//! The phone service and what it shares with Phone's command line: the
//! service itself (`service`, which `olo-phoned` runs) and the finding
//! of one-time codes in messages (`codes`). Nothing here draws: the
//! window is `olo-phone`'s (main.rs, window.rs).

pub mod calling;
pub mod codes;
pub mod kept;
pub mod others;
pub mod service;

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
#[allow(dead_code)]
mod test_language;

use olo_protocol::phone::Conversation;
use olo_system::phone::pbap;

/// Reject group targets before interpreting a name as a number or an
/// email address. The phone service enforces this for older clients too.
pub fn group_target(threads: &[Conversation], target: &str) -> bool {
    let target = target.trim();
    Conversation::is_group_key(target)
        || (!target.is_empty()
            && threads
                .iter()
                .any(|t| t.is_group() && (t.key == target || (t.name.trim().eq_ignore_ascii_case(target) || (!target.is_ascii() && t.name.trim().to_lowercase() == target.to_lowercase())))))
}

/// An old conversation key can be the last ten digits of a longer
/// number. Do not interpret a local address as that foreign number.
pub fn needs_country_code<'a>(threads: &'a [Conversation], who: &str, contacts: impl Iterator<Item = &'a str>) -> bool {
    let Some(number) = pbap::number(who) else { return false };
    if number.starts_with('+') {
        return false;
    }
    threads.iter().any(|t| !t.is_group() && t.key == number && pbap::key(&t.address) != number)
        || pbap::ambiguous_local(&number, threads.iter().filter(|t| !t.is_group()).map(|t| t.address.as_str()).chain(contacts))
}

/// Keep old keys as opaque references. It is the stored address that
/// tells us where an incoming message belongs.
pub fn conversation_key<'a>(threads: &'a [Conversation], address: &'a str, contacts: impl Iterator<Item = &'a str> + Clone) -> String {
    let key = pbap::key(address);
    let literal = pbap::number(address);
    let mut similar = None;
    let mut several = false;
    for thread in threads {
        if thread.is_group() || pbap::key(&thread.address) != key {
            continue;
        }
        if pbap::number(&thread.address) == literal {
            return thread.key.clone();
        }
        several |= similar.replace(thread).is_some();
    }
    if let Some(thread) = similar
        && !several
        && !needs_country_code(threads, address, contacts.clone())
        && !pbap::ambiguous_local(&thread.address, threads.iter().filter(|t| !t.is_group()).map(|t| t.address.as_str()).chain(contacts).chain([address]))
    {
        return thread.key.clone();
    }
    if !threads.iter().any(|t| t.key == key) {
        return key;
    }
    // An older history may already own this key for another address.
    let mut next = literal.unwrap_or(key);
    while threads.iter().any(|t| t.key == next) {
        next.insert_str(0, "address:");
    }
    next
}

type Upgrade = Box<dyn FnOnce() + Send>;

/// Olo sends SIGURG after replacing the executable. Let the service
/// finish the handover on its own event loop.
fn upgrade_on_signal(queue: impl Fn(Upgrade) + Send + 'static) {
    static FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    extern "C" fn on_signal(_: libc::c_int) {
        let fd = FD.load(std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: write(2) is async-signal-safe.
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }
    let mut fds = [0; 2];
    // SAFETY: a pipe and a signal handler that only writes to it.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return;
        }
        FD.store(fds[1], std::sync::atomic::Ordering::Relaxed);
        libc::signal(libc::SIGURG, on_signal as *const () as libc::sighandler_t);
    }
    let read = fds[0];
    std::thread::Builder::new()
        .name("upgrade".into())
        .spawn(move || {
            loop {
                let mut b = [0u8; 1];
                // SAFETY: reading one byte into our buffer.
                if unsafe { libc::read(read, b.as_mut_ptr().cast(), 1) } != 1 {
                    return;
                }
                let exe = std::fs::read_link("/proc/self/exe").unwrap_or_default();
                let Some(path) = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) else { continue };
                let path = path.to_owned();
                queue(Box::new(move || {
                    tracing::info!("phone: upgraded: starting again as the new version");
                    // The listener closes on exec. Leave its name in place
                    // so an exec failure cannot strand the running service.
                    let e = olo_xdg::exec_self(std::process::Command::new(path).args(std::env::args_os().skip(1)));
                    tracing::warn!("phone: couldn't start the new version: {e}");
                }));
            }
        })
        .expect("thread");
}
