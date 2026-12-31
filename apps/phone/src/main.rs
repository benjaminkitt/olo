//! olo-phone: the phone (an iPhone's or an Android phone's messages,
//! contacts and one-time codes, spoken to by Olo itself over Bluetooth).
//! With nothing asked it is Phone, the app (window.rs: the conversations
//! and the contacts; `--open WHO` at a conversation); the rest is the
//! command line, for people and agents alike, which asks the session's
//! phone service on its socket: how the phone stands, the conversations,
//! sending, and Olo's settings for it. The service is a program of its
//! own, `olo-phoned` (service.rs, in this crate's library): it has
//! nothing of a window in it, and the window's kit linked beside it cost
//! it 3.5 MB at rest (8.7 to 12.2 MB, measured).

mod demo;
#[cfg(test)]
mod lint;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;
mod window;

use olo_phone::codes;

/// A line on standard output; a reader gone (`| head`) isn't an error.
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

use std::{process::ExitCode, time::Duration};

use olo_protocol::phone::{self, AgentCodes, Conversation, Notify, PhoneSettings, PhoneState, Reply, Request};

const USAGE: &str = "usage: olo-phone [COMMAND]
  (nothing)                   Phone, the app: the conversations and the
                              contacts in a window
  --open WHO                  the app, at a conversation (its key or name)
  tel:NUMBER                  the app, at the number's card (Call calls it)
  --status [--json]           the phone: paired, connected, its battery,
                              how many conversations and unread messages
  --conversations [--json]    the conversations, the latest first
  --read WHO [--json]         read a conversation by key, name or number
  --mark-read WHO             mark the conversation as read
                              For groups, use the key from --conversations.
  --send TO TEXT…             send to a number, address or direct conversation
  --reply TO TEXT…            same as --send. Reply to groups on your phone.
  --contacts [QUERY] [--json] the phone's contacts
  --reconnect                 try the phone again now
  --call NUMBER|NAME          call through the phone, its sound here
  --answer | --hang-up        the call ringing, answered here; the call
                              ended (or declined)
  --music [play|pause|toggle|next|previous]
                              what the phone is playing; or play, pause
                              or skip it
  --code                      the latest one-time code, while it's good
  --copy-code                 the same, put on the clipboard
  --find-code                 what code a message has (read from standard
                              input; nothing is sent or kept)
  --settings [--json]         Olo's settings for the phone
  --set SETTING VALUE         notify: messages|nothing
                              show-text, codes, codes-in-browser,
                              copy-codes: on|off
                              agent-screens: give|ask|never
  (the session's service is olo-phoned)";

const REPLY_ON_PHONE: &str = "Reply to this group on your phone.";

fn main() -> ExitCode {
    olo_crash::install();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    // (As the service was started before it had a program of its own:
    // one still running from then starts again so across an upgrade, for
    // the moment until the session ends it and starts olo-phoned.)
    if args.first().is_some_and(|a| a == "--service") {
        olo_phone::service::run();
    }
    let json = args.iter().any(|a| a == "--json");
    args.retain(|a| a != "--json");
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let rest = |i: usize| args.get(i..).map(|a| a.join(" ")).unwrap_or_default();
    match arg(0).as_str() {
        "" | "--open" => app(&args),
        // A `tel:` link opened (a number in an event's notes): its card.
        a if a.get(..4).is_some_and(|t| t.eq_ignore_ascii_case("tel:")) => app(&args),
        "--status" => status(json),
        "--conversations" => conversations(|all| {
            if json {
                out!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
                return Ok(());
            }
            for t in &all {
                let unread = match t.unread() {
                    0 => String::new(),
                    n => format!(" ({n} unread)"),
                };
                let group = if t.is_group() { " (group)" } else { "" };
                out!("{}{group}{unread}  [{}]", t.name, t.key);
                if let Some(m) = t.messages.last() {
                    let preview = one_line(&m.text, 100);
                    if m.outgoing || t.is_group() {
                        out!("    {}: {preview}", sender(t, m));
                    } else {
                        out!("    {preview}");
                    }
                }
            }
            Ok(())
        }),
        "--read" if !arg(1).is_empty() => conversations(|all| {
            let Some(t) = find(&all, &arg(1))? else { return Err(format!("no conversation “{}” (--conversations lists them)", arg(1))) };
            if json {
                out!("{}", serde_json::to_string_pretty(t).unwrap_or_default());
                return Ok(());
            }
            if t.is_group() {
                out!("{} (group)", t.name);
                out!("{REPLY_ON_PHONE}");
            } else {
                out!("{} ({})", t.name, t.address);
            }
            for m in &t.messages {
                out!("{}  {}: {}", clock(m.at), sender(t, m), m.text);
            }
            Ok(())
        }),
        "--send" | "--reply" if !arg(2).is_empty() => {
            let to = arg(1);
            done(ask(&Request::Conversations).and_then(|r| {
                let threads = r.conversations.unwrap_or_default();
                let target = to.trim();
                // A group label can include email addresses.
                if olo_phone::group_target(&threads, target) {
                    return Err(REPLY_ON_PHONE.into());
                }
                let address = if target.contains('@') || olo_system::phone::pbap::number(target).is_some() {
                    target
                } else {
                    let Some(t) = find(&threads, target)? else { return Err(format!("no conversation “{target}”")) };
                    let address = t.address.trim();
                    if address.is_empty() {
                        return Err("This conversation has no address.".into());
                    }
                    if olo_phone::group_target(&threads, address) {
                        return Err(REPLY_ON_PHONE.into());
                    }
                    address
                };
                // An older service will interpret an address matching
                // another conversation’s saved key as that recipient.
                if olo_phone::needs_country_code(&threads, address, std::iter::empty()) {
                    return Err("Use the full phone number, including the country code.".into());
                }
                let address = olo_system::phone::pbap::number(address).unwrap_or_else(|| address.to_owned());
                ask(&Request::Send { to: address, text: rest(2) })
            }))
        }
        "--mark-read" if !arg(1).is_empty() => conversations(|all| {
            let Some(t) = find(&all, &arg(1))? else { return Err(format!("no conversation “{}”", arg(1))) };
            ask(&Request::MarkRead { key: t.key.clone() }).map(|_| ())
        }),
        "--contacts" => match ask(&Request::Contacts { query: rest(1) }) {
            Ok(r) => {
                let people = r.contacts.unwrap_or_default();
                if json {
                    out!("{}", serde_json::to_string_pretty(&people).unwrap_or_default());
                } else {
                    for p in &people {
                        out!("{}  {}", p.name, p.phones.iter().chain(&p.emails).cloned().collect::<Vec<_>>().join(", "));
                    }
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        },
        "--reconnect" => done(ask(&Request::Reconnect)),
        // A call through the phone, its sound here (to a number, or a
        // contact's name); the call ringing answered here; hung up.
        "--call" if !arg(1).is_empty() => {
            let who = args[1..].join(" ");
            if who.trim().is_empty() {
                return fail("No number to call.");
            }
            if olo_system::phone::pbap::number(&who).is_some() {
                return done(ask(&Request::Call { number: who }));
            }
            // A group title can also match a contact. Check before
            // replacing the requested name with that contact’s number.
            done(ask(&Request::Conversations).and_then(|r| {
                if olo_phone::group_target(&r.conversations.unwrap_or_default(), &who) {
                    return Err("To call someone in this group, use their phone number.".into());
                }
                let number = if who.chars().any(|c| c.is_ascii_digit()) {
                    who
                } else {
                    let people = ask(&Request::Contacts { query: who.clone() })?.contacts.unwrap_or_default();
                    // Contacts searches by substring. An exact name wins,
                    // but duplicate cards must agree on the full number.
                    let query = who.trim().to_lowercase();
                    let exact = |p: &phone::Person| p.name.trim().to_lowercase() == query;
                    let has_exact = people.iter().any(exact);
                    let mut numbers =
                        people.into_iter().filter(|p| !has_exact || exact(p)).flat_map(|p| p.phones).filter(|n| !n.trim().is_empty()).map(|n| olo_system::phone::pbap::number(&n).unwrap_or(n));
                    let Some(number) = numbers.next() else {
                        return Err(format!("no contact named {who} has a number"));
                    };
                    if numbers.any(|n| n != number) {
                        return Err(format!("more than one number matches “{who}”. Use a phone number from --contacts."));
                    }
                    number
                };
                ask(&Request::Call { number })
            }))
        }
        "--answer" => done(ask(&Request::Answer)),
        "--hang-up" => done(ask(&Request::HangUp)),
        // What it's playing (said); or its remote control pressed.
        "--music" if arg(1).is_empty() => match phone::ask(&Request::Status, Duration::from_secs(5)).map(|r| r.state.unwrap_or_default().music) {
            Ok(Some(m)) => {
                out!("{}: {}", if m.playing { "playing" } else { "paused" }, m.line());
                ExitCode::SUCCESS
            }
            Ok(None) => {
                out!("nothing");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e.to_string()),
        },
        "--music" => match phone::MusicAction::parse(&arg(1)) {
            Some(action) => done(ask(&Request::Music { action })),
            None => fail("--music takes play, pause, toggle, next or previous"),
        },
        "--code" => match ask(&Request::Code) {
            Ok(r) => {
                out!("{}", r.code.unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        },
        "--copy-code" => match ask(&Request::Code) {
            Ok(r) => {
                // (Held until something else is copied.)
                use zeroize::Zeroize as _;
                let mut code = r.code.unwrap_or_default();
                let held = olo_kit_base::clipboard::hold(olo_kit_base::clipboard::text(&code));
                code.zeroize();
                match held {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => fail(&format!("can't copy: {e}")),
                }
            }
            Err(e) => fail(&e),
        },
        "--find-code" => {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut text);
            match codes::find(&text) {
                Some(c) if json => out!("{}", serde_json::json!({"code": c.code, "site": c.domain, "from": c.service})),
                Some(c) => {
                    out!("{}", c.code);
                    if let Some(s) = c.service {
                        out!("from: {s}");
                    }
                    if let Some(d) = c.domain {
                        out!("for the site: {d}");
                    }
                }
                None if json => out!("null"),
                None => {
                    out!("no code in it");
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        "--settings" => {
            let s = PhoneSettings::load();
            if json {
                out!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
            } else {
                let on = |b: bool| if b { "on" } else { "off" };
                out!("notify: {}", s.notify.label().to_lowercase());
                out!("show-text: {}", on(s.show_text));
                out!("codes: {}", on(s.codes));
                out!("codes-in-browser: {}", on(s.codes_in_browser));
                out!("agent-screens: {}", s.agent_screens.word());
                out!("copy-codes: {}", on(s.copy_codes));
                out!("others: {}", on(s.others));
                out!("calls: {}", on(s.calls));
            }
            ExitCode::SUCCESS
        }
        "--set" => {
            let mut s = PhoneSettings::load();
            let on = on_off(&arg(2));
            let set = match (arg(1).as_str(), arg(2).as_str()) {
                ("notify", "messages") => Some(s.notify = Notify::Messages),
                ("notify", "nothing") => Some(s.notify = Notify::Nothing),
                ("show-text", _) => on.map(|v| s.show_text = v),
                ("codes", _) => on.map(|v| s.codes = v),
                ("codes-in-browser", _) => on.map(|v| s.codes_in_browser = v),
                ("copy-codes", _) => on.map(|v| s.copy_codes = v),
                ("others", _) => on.map(|v| s.others = v),
                ("calls", _) => on.map(|v| s.calls = v),
                ("agent-screens", w) => AgentCodes::from_word(w).map(|v| s.agent_screens = v),
                _ => None,
            };
            match set.map(|()| s.save()) {
                Some(Ok(())) => ExitCode::SUCCESS,
                Some(Err(e)) => fail(&format!("can't write {}: {e}", PhoneSettings::path().display())),
                None => usage(),
            }
        }
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn fail(why: &str) -> ExitCode {
    eprintln!("olo-phone: {why}");
    ExitCode::FAILURE
}

fn on_off(v: &str) -> Option<bool> {
    match v {
        "on" | "yes" | "true" | "1" => Some(true),
        "off" | "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// Ask the service; its answer, or why not, said plainly.
fn ask(request: &Request) -> Result<Reply, String> {
    match phone::ask(request, Duration::from_secs(90)) {
        Ok(r) if r.ok => Ok(r),
        Ok(r) => Err(r.error.unwrap_or_else(|| "the phone service said no".into())),
        Err(e) => Err(format!("the phone service isn't running ({e})")),
    }
}

fn done(answer: Result<Reply, String>) -> ExitCode {
    match answer {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => fail(&e),
    }
}

/// Do `with` the conversations.
fn conversations(with: impl FnOnce(Vec<Conversation>) -> Result<(), String>) -> ExitCode {
    match ask(&Request::Conversations).and_then(|r| with(r.conversations.unwrap_or_default())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&e),
    }
}

fn sender<'a>(t: &'a Conversation, message: &'a phone::Message) -> &'a str {
    if message.outgoing {
        "you"
    } else if t.is_group() {
        message.sender_label().unwrap_or("Unknown sender")
    } else {
        &t.name
    }
}

/// Exact keys come first. Only a direct conversation can be found
/// by name or address. A group's members can change over time.
fn find<'a>(all: &'a [Conversation], which: &str) -> Result<Option<&'a Conversation>, String> {
    let which = which.trim();
    if which.is_empty() {
        return Ok(None);
    }
    let unique = |matches: &dyn Fn(&Conversation) -> bool| {
        let mut rows = all.iter().filter(|t| matches(t));
        let first = rows.next();
        if rows.next().is_some() {
            return Err(format!("more than one conversation matches “{which}”. Use a key from --conversations."));
        }
        Ok(first)
    };
    if let Some(t) = unique(&|t| t.key == which)? {
        return Ok(Some(t));
    }
    if Conversation::is_group_key(which) {
        return Ok(None);
    }
    if olo_phone::group_target(all, which) {
        return Err("To open a group, use its key from --conversations.".into());
    }
    if which.contains('@') || olo_system::phone::pbap::number(which).is_some() {
        let key = olo_phone::conversation_key(all, which, std::iter::empty());
        return unique(&|t| t.key == key);
    }
    unique(&|t| t.name.eq_ignore_ascii_case(which))
}

fn one_line(s: &str, most: usize) -> String {
    let line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > most { format!("{}…", line.chars().take(most).collect::<String>()) } else { line }
}

/// A time, as this computer's clock says it.
fn clock(at: i64) -> String {
    use chrono::TimeZone as _;
    chrono::Local.timestamp_opt(at, 0).single().map_or_else(String::new, |t| t.format("%Y-%m-%d %H:%M").to_string())
}

/// Phone, the app: its window (one process: asked for again, the one
/// running comes forward, at the conversation asked for).
fn app(args: &[String]) -> ExitCode {
    use olo_kit::instance::{self, Launch};
    if instance::forward(window::APP_ID, args) {
        return ExitCode::SUCCESS;
    }
    let first = args.to_vec();
    olo_kit::run(window::APP_ID, move |app| {
        let window = olo_kit::open_window(window::options(), window::Phone::new);
        instance::listen(window::APP_ID, olo_kit::proxy());
        let tell = |window: &olo_kit::WindowHandle<window::Phone>, args: Vec<String>| {
            window.update(move |v, cx| olo_kit::View::message(v, window::Msg::Launch(args), cx));
        };
        if first.iter().any(|a| a == "--open" || window::tel_number(a).is_some()) {
            tell(&window, first.clone());
        }
        let to = window.clone();
        olo_kit::message_handler(app, move |message, _| {
            if let Ok(launch) = message.downcast::<Launch>() {
                olo_kit::raise(Some(&to));
                tell(&to, launch.args.clone());
            }
        });
    });
    ExitCode::SUCCESS
}

fn status(json: bool) -> ExitCode {
    let state = match phone::ask(&Request::Status, Duration::from_secs(5)) {
        Ok(r) => r.state.unwrap_or_default(),
        // Not running: what it last published, if anything.
        Err(_) => PhoneState::load(),
    };
    if json {
        out!("{}", serde_json::to_string_pretty(&state).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    if state.paired() {
        out!("{}: {}", state.name, state.words());
    } else {
        out!("{}", state.words());
    }
    if !state.trouble.is_empty() {
        out!("  {}", state.trouble);
    }
    if state.link.connected() {
        out!("  {} conversations, {} unread{}", state.conversations, state.unread, if state.contacts { "" } else { "; its contacts haven't come" });
    }
    if let Some(m) = &state.music {
        out!("  {}: {}", if m.playing { "playing" } else { "paused" }, m.line());
    }
    if let Some(call) = state.call {
        out!("  {}", call.words());
    }
    if state.others {
        out!("  its other notifications come here too");
    }
    if !state.model.is_empty() {
        out!("  it says it is {}", state.model);
    }
    if state.paired() {
        out!("  its picture: {}", state.picture());
    }
    ExitCode::SUCCESS
}
