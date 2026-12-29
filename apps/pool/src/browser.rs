//! A sign-in made for a pool alone, in the person's browser, as its
//! window begins it (`olo_token_pool::websignin`): this computer's pool's
//! (the Token Manager app) and a Rex host's (Olo Rex Client's window of it)
//! alike, since the browser is here either way. What it makes is the
//! caller's to give its pool.

use std::time::{Duration, Instant};

use olo_token_pool::{
    import::Found,
    model::Provider,
    signin::Cancel,
    websignin::{self, Ended, Words},
};

/// How long the sign-in page is waited for.
pub const WAIT: Duration = Duration::from_secs(10 * 60);

/// What the page says once it has come back, in the person's language.
fn words() -> Words {
    let tr = |s: &'static str| olo_kit::words::tr(s).to_string();
    Words {
        title: tr("Token Manager"),
        done: tr("Signed in"),
        close: tr("Token Manager has this sign-in now. You can close this tab."),
        failed: tr("The sign-in wasn’t finished"),
        reason: olo_kit::words::of_said,
        earlier: tr("This page is from a sign-in that is no longer waited for. Close it, and begin again in Token Manager."),
    }
}

/// `p`'s sign-in made in the browser (for the account of `hint`, an
/// email, where there is one): its page opened there, `opened` told its
/// address (to copy it to another browser), then waited for until it
/// comes back, `cancel` is asked or `until` passes. Blocks: a worker's.
pub fn sign_in(p: Provider, hint: Option<&str>, cancel: &Cancel, until: Instant, opened: impl FnOnce(&str)) -> Result<Found, Ended> {
    websignin::sign_in(p, hint, cancel, until, &words(), |url| {
        opened(url);
        olo_xdg::open::open(&olo_xdg::open::Target::Url(url.to_owned())).map_err(|e| e.to_string())
    })
}

/// What is said, whole, of a sign-in made in the browser for one account
/// (`wanted`, its name and email) as another (`email`, which is `name` in
/// the pool: there already, `again`, or added now): what became of it,
/// and how the one wanted is signed in.
pub fn another_said(wanted: (&str, &str), email: &str, name: &str, again: bool) -> String {
    let who = olo_kit::tr!("You signed in as {}, not as {}.", email, wanted.1);
    let then = if again { olo_kit::tr!("{} is signed in again; {} still isn’t.", name, wanted.0) } else { olo_kit::tr!("{} joined Token Manager; {} still isn’t signed in.", name, wanted.0) };
    let how =
        olo_kit::words::tr("Your browser was signed in as that account. Sign out of it there first, or choose Accounts ▸ Copy Sign-In Link once the page opens and paste it into a private window.");
    format!("{who} {then} {how}")
}
