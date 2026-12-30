//! `oa pin outline`, `find` and `comments`, the board's verbs (`resolve`, `reopen`, `band`,
//! and `oa pin set`'s `--emphasis`, `--hue`, `--density`, `--band`, `--first`, `--last`,
//! `--before`, `--after` and `--by-date`) and the comments' (`comment`, `comment-edit`,
//! `comment-rm`, `thread`) (#166, #208, #186). The outline and Find are worked out here from the pins as
//! the daemon lists them, with the same functions the app uses, so both say the same.

use std::path::Path;

use olo_armada_proto::pin_board::{LEFT, PinArrange, PinAt, PinBand, PinBandAsk, PinComment, PinCommentAsk, PinCommentsWhich, PinThreadFull, PinThreads, Reader, ReceiptState, TAKES_NO_WORDS};
use olo_armada_proto::pin_view::outline::{self, Kind, Outline};
use olo_armada_proto::{PINS_BOARD, PINS_COMMENTS, PinInfo, Request, ResponseData, RpcEnvelope, RpcReply};

/// The verbs this module answers, after `oa pin`.
const VERBS: [&str; 10] = ["outline", "find", "comments", "resolve", "reopen", "band", "comment", "comment-edit", "comment-rm", "thread"];

/// Whether `args` (from `pin`) are one of this module's verbs.
pub fn handles(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "pin") && args.get(1).is_some_and(|verb| VERBS.contains(&verb.as_str()))
}

/// `oa pin VERB …` of this module, run: the exit code.
pub fn run(args: &[String], json: bool) -> i32 {
    let sock = match crate::server::client_socket_path() {
        Ok(sock) => sock,
        Err(why) => {
            eprintln!("error: {why}");
            return 2;
        }
    };
    match run_at(&sock, &args[1..], json) {
        Ok(code) => code,
        Err(Said::Usage(why)) => {
            eprintln!("error: {why}");
            2
        }
        Err(Said::Failed(why)) => {
            eprintln!("error: {why}");
            1
        }
    }
}

enum Said {
    /// The command was given wrong: nothing was sent.
    Usage(String),
    /// The daemon couldn't be asked, or refused.
    Failed(String),
}

fn usage(why: impl Into<String>) -> Said {
    Said::Usage(why.into())
}

fn call(sock: &Path, req: Request) -> Result<RpcReply, String> {
    crate::server::unix_rpc(sock, &RpcEnvelope { id: 1, caller: crate::cli::local_caller(), request: req })
}

/// `req`'s answer, or its refusal in its words.
fn asked(sock: &Path, req: Request) -> Result<Option<ResponseData>, Said> {
    match call(sock, req) {
        Ok(reply) if reply.ok => Ok(reply.data),
        Ok(reply) => Err(Said::Failed(format!("({}) {}", reply.error_code.as_deref().unwrap_or("error"), reply.error.as_deref().unwrap_or("unknown error")))),
        Err(why) => Err(Said::Failed(why)),
    }
}

/// The daemon's level of pins, refused in words where it is below `least` (`what` names what
/// it is older than).
fn level_at_least(sock: &Path, least: u32, what: &str) -> Result<u32, Said> {
    let level = match asked(sock, Request::DaemonStatus)? {
        Some(ResponseData::DaemonStatus(status)) => status.pins,
        _ => return Err(Said::Failed("olo-armadad here didn’t say its status. Nothing was sent.".into())),
    };
    if level < least {
        return Err(Said::Failed(format!("olo-armadad here is older than {what} (`oa status` says its version): update Olo on this host. Nothing was sent.")));
    }
    Ok(level)
}

/// The board of `tree`, asked for: its pins, its bands (none of a daemon older than bands), and
/// the daemon's level of pins.
fn pins_and_bands(sock: &Path, tree: &str) -> Result<(Vec<PinInfo>, Vec<PinBand>, u32), Said> {
    let level = level_at_least(sock, 0, "pins")?;
    let pins = match asked(sock, Request::PinList { tree_id: tree.to_owned() })? {
        Some(ResponseData::Pins(pins)) => pins,
        _ => Vec::new(),
    };
    let bands = if level >= PINS_BOARD {
        match asked(sock, Request::PinBands { tree_id: tree.to_owned(), ask: PinBandAsk::List })? {
            Some(ResponseData::PinBands(bands)) => bands,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok((pins, bands, level))
}

/// The threads of `tree` asked for, and whose comments are new in them.
fn threads(sock: &Path, tree: &str, name: Option<String>, which: PinCommentsWhich) -> Result<PinThreads, Said> {
    match asked(sock, Request::PinComments { tree_id: tree.to_owned(), name, which })? {
        Some(ResponseData::PinComments(threads)) => Ok(threads),
        _ => Ok(PinThreads::default()),
    }
}

/// `thread`'s comments shown to `reader`: all of them, or those new to them alone.
fn shown<'a>(thread: &'a PinThreadFull, reader: Option<&Reader>, only_new: bool) -> Vec<&'a PinComment> {
    let Some(reader) = reader.filter(|_| only_new) else { return thread.comments.iter().collect() };
    let seen = thread.summary().seen_by(reader);
    thread.comments.iter().filter(|c| c.deleted.is_none() && c.id > seen && c.author() != *reader).collect()
}

/// The words of `TEXT` at `args[at]`, or of `--file PATH` (`-`: what is piped in).
fn words(args: &[String], at: usize, shape: &str) -> Result<String, Said> {
    if let Some(path) = crate::cli::flag_val(args, "--file") {
        if args.len() != at + 2 {
            return Err(usage(shape));
        }
        return crate::cli::words_of_file(&path).map_err(Said::Failed);
    }
    match args.get(at) {
        Some(text) if args.len() == at + 1 && !text.starts_with("--") => Ok(text.clone()),
        _ => Err(usage(shape)),
    }
}

fn run_at(sock: &Path, args: &[String], json: bool) -> Result<i32, Said> {
    let at = |i: usize| args.get(i).map(String::as_str).filter(|a| !a.starts_with("--"));
    let tree = |shape: &str| at(1).map(str::to_owned).ok_or_else(|| usage(shape));
    let name = |shape: &str| at(2).map(str::to_owned).ok_or_else(|| usage(shape));
    let verb = args[0].as_str();
    let answered = match verb {
        "outline" => {
            const SHAPE: &str = "oa pin outline TREE [--json]";
            let tree = tree(SHAPE)?;
            if args.len() != 2 {
                return Err(usage(SHAPE));
            }
            let (pins, bands, level) = pins_and_bands(sock, &tree)?;
            // (Whose comments are new: as the daemon knows who asks, none of one older than
            // comments. Its pins count them, so no thread is asked for.)
            let reader = if level >= PINS_COMMENTS { threads(sock, &tree, None, PinCommentsWhich::Reader)?.reader } else { None };
            let outline = outline::outline(&pins, &bands, reader.as_ref(), &outline::plain_title);
            if json {
                println!("{}", serde_json::to_string_pretty(&outline).unwrap_or_default());
            } else {
                print_outline(&outline, reader.is_some());
            }
            return Ok(0);
        }
        "find" => {
            const SHAPE: &str = "oa pin find TREE WORDS… [--json]";
            let tree = tree(SHAPE)?;
            let query = args[2..].join(" ");
            if query.trim().is_empty() {
                return Err(usage(SHAPE));
            }
            let (pins, bands, _) = pins_and_bands(sock, &tree)?;
            let ordered = olo_armada_proto::pin_board::in_page_order(&pins, &bands);
            let gathered: Vec<_> = ordered.iter().map(|p| outline::gather(p, &pins, &outline::plain_title)).collect();
            let mut found = outline::find(ordered.iter().copied().zip(gathered.iter()), &query, &|| false);
            let more = found.len() > outline::MOST_FOUND;
            found.truncate(outline::MOST_FOUND);
            if json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "found": found, "more": more })).unwrap_or_default());
                return Ok(i32::from(found.is_empty()));
            }
            if found.is_empty() {
                println!("Not found");
                return Ok(1);
            }
            for f in &found {
                let what = match f.kind {
                    Kind::Pin => "pin",
                    Kind::Section => "section",
                    Kind::Block => "in",
                };
                let section = f.section.as_deref().map(|s| format!(" › {s}")).unwrap_or_default();
                let resolved = if f.resolved { " (resolved)" } else { "" };
                println!("{}{section}{resolved}  {what}: {}", f.pin, f.words);
            }
            if more {
                println!("More than {} matches: give more words to narrow them.", outline::MOST_FOUND);
            }
            return Ok(0);
        }
        "comments" => {
            const SHAPE: &str = "oa pin comments TREE [NAME] [--open|--resolved|--new] [--json]";
            let tree = tree(SHAPE)?;
            let name = at(2).map(str::to_owned);
            let flags: Vec<&str> = args[if name.is_some() { 3 } else { 2 }..].iter().map(String::as_str).collect();
            let which = match flags.as_slice() {
                [] => PinCommentsWhich::All,
                ["--open"] => PinCommentsWhich::Open,
                ["--resolved"] => PinCommentsWhich::Resolved,
                ["--new"] => PinCommentsWhich::New,
                _ => return Err(usage(SHAPE)),
            };
            level_at_least(sock, PINS_COMMENTS, "comments on pins")?;
            let new = matches!(which, PinCommentsWhich::New);
            let PinThreads { reader, threads, .. } = threads(sock, &tree, name, which)?;
            let reader = reader.as_ref();
            if json {
                let printed: Vec<_> = threads.iter().map(|t| PinThreadFull { comments: shown(t, reader, new).into_iter().cloned().collect(), ..t.clone() }).collect();
                println!("{}", serde_json::to_string_pretty(&printed).unwrap_or_default());
            } else {
                print_threads(&threads, reader, new);
            }
            // (Read: what was printed is seen, to the last of it and no further, as a person's
            // opening the thread marks it. One written meanwhile is still new.)
            let mut code = 0;
            for thread in threads.iter().filter(|t| reader.is_some_and(|r| t.summary().unseen_by(r) > 0)) {
                let to = shown(thread, reader, new).last().map(|c| c.id);
                if let Err(Said::Failed(why) | Said::Usage(why)) = asked(sock, Request::PinComment { tree_id: tree.clone(), name: thread.pin.clone(), ask: PinCommentAsk::Read { to } }) {
                    // (The rest are still said. What failed is new again the next time.)
                    eprintln!("error: the comments on {} couldn’t be marked read: {why}", thread.pin);
                    code = 1;
                }
            }
            return Ok(code);
        }
        "resolve" | "reopen" => {
            let shape = format!("oa pin {verb} TREE NAME");
            let (tree, name) = (tree(&shape)?, name(&shape)?);
            if args.len() != 3 {
                return Err(usage(shape));
            }
            level_at_least(sock, PINS_BOARD, "resolving a pin")?;
            asked(sock, Request::PinResolve { tree_id: tree, name, resolved: verb == "resolve" })?
        }
        "band" => {
            const SHAPE: &str = "oa pin band add TREE BAND [--before BAND|--after BAND] [--folded], rename TREE BAND NEW, rm TREE BAND, or list TREE";
            let op = at(1).ok_or_else(|| usage(SHAPE))?;
            let tree = at(2).map(str::to_owned).ok_or_else(|| usage(SHAPE))?;
            const BESIDE: [&str; 2] = ["--before", "--after"];
            const FOLDED: [&str; 1] = ["--folded"];
            // (A band's name is whatever stands in its place, `--draft` too; only in one's place
            // to be added is an option taken for one whose name was left out.)
            let band = || args.get(3).cloned().ok_or_else(|| usage(SHAPE));
            let ask = match op {
                "list" if args.len() == 3 => PinBandAsk::List,
                "add" => {
                    let name = band()?;
                    if is_option(&name, BESIDE.iter().chain(&FOLDED)) {
                        return Err(usage(SHAPE));
                    }
                    let given = joined(&args[4..], &BESIDE, BESIDE.iter().chain(&FOLDED));
                    let options = crate::cli::options_of(&given, &BESIDE, &FOLDED).map_err(|why| usage(format!("{why}. {SHAPE}")))?;
                    PinBandAsk::Add { name, before: options.get("--before").cloned(), after: options.get("--after").cloned(), folded: options.contains_key("--folded") }
                }
                "rename" if args.len() == 5 => PinBandAsk::Rename { name: band()?, to: args[4].clone() },
                "rm" if args.len() == 4 => PinBandAsk::Remove { name: band()? },
                _ => return Err(usage(SHAPE)),
            };
            level_at_least(sock, PINS_BOARD, "bands")?;
            let answer = asked(sock, Request::PinBands { tree_id: tree, ask })?;
            if let (false, Some(ResponseData::PinBands(bands))) = (json, &answer) {
                // (Resolved, which a person folded, is given with them: the board's, no band.)
                let bands: Vec<_> = bands.iter().filter(|b| b.name != olo_armada_proto::pin_board::RESOLVED_BAND).collect();
                if bands.is_empty() {
                    println!("no bands (add one with: oa pin band add TREE BAND)");
                }
                for band in bands {
                    println!("{}{}", band.name, if band.folded { "  (starts folded)" } else { "" });
                }
                return Ok(0);
            }
            answer
        }
        "comment" => {
            const SHAPE: &str = "oa pin comment TREE NAME TEXT, or oa pin comment TREE NAME --file PATH";
            let (tree, name) = (tree(SHAPE)?, name(SHAPE)?);
            let text = words(args, 3, SHAPE)?;
            level_at_least(sock, PINS_COMMENTS, "comments on pins")?;
            asked(sock, Request::PinComment { tree_id: tree, name, ask: PinCommentAsk::Add { text } })?
        }
        "comment-edit" => {
            const SHAPE: &str = "oa pin comment-edit TREE NAME ID TEXT, or oa pin comment-edit TREE NAME ID --file PATH";
            let (tree, name) = (tree(SHAPE)?, name(SHAPE)?);
            let id = at(3).and_then(|id| id.trim_start_matches('#').parse::<u64>().ok()).ok_or_else(|| usage(SHAPE))?;
            let text = words(args, 4, SHAPE)?;
            level_at_least(sock, PINS_COMMENTS, "comments on pins")?;
            asked(sock, Request::PinComment { tree_id: tree, name, ask: PinCommentAsk::Edit { id, text, rev: None } })?
        }
        "comment-rm" => {
            const SHAPE: &str = "oa pin comment-rm TREE NAME ID";
            let (tree, name) = (tree(SHAPE)?, name(SHAPE)?);
            let id = at(3).and_then(|id| id.trim_start_matches('#').parse::<u64>().ok()).filter(|_| args.len() == 4).ok_or_else(|| usage(SHAPE))?;
            level_at_least(sock, PINS_COMMENTS, "comments on pins")?;
            asked(sock, Request::PinComment { tree_id: tree, name, ask: PinCommentAsk::Remove { id } })?
        }
        "thread" => {
            const SHAPE: &str = "oa pin thread resolve|reopen|read TREE NAME";
            let ask = match at(1) {
                Some("resolve") => PinCommentAsk::Resolve,
                Some("reopen") => PinCommentAsk::Reopen,
                Some("read") => PinCommentAsk::Read { to: None },
                _ => return Err(usage(SHAPE)),
            };
            let (tree, name) = (at(2).map(str::to_owned).ok_or_else(|| usage(SHAPE))?, at(3).map(str::to_owned).ok_or_else(|| usage(SHAPE))?);
            if args.len() != 4 {
                return Err(usage(SHAPE));
            }
            level_at_least(sock, PINS_COMMENTS, "comments on pins")?;
            asked(sock, Request::PinComment { tree_id: tree, name, ask })?
        }
        _ => return Err(usage(format!("oa pin {verb}: no such verb"))),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&answered).unwrap_or_default());
        return Ok(0);
    }
    match answered {
        Some(ResponseData::Pins(pins)) => crate::pin_cmd::print(&pins),
        Some(ResponseData::PinComments(answer)) => print_threads(&answer.threads, None, false),
        _ => {}
    }
    Ok(0)
}

/// `oa pin set`'s options of the board: those with a value after them, and those without.
const VALUED: [&str; 6] = ["--emphasis", "--hue", "--density", "--band", "--before", "--after"];
const BARE: [&str; 3] = ["--first", "--last", "--by-date"];

/// The other options of `oa pin set`, which are never the value of the one before them.
const SET: [&str; 10] = ["--title", "--view", "--data", "--owner", "--kind", "--picture", "--wide", "--no-look", "--attention", "--out"];

/// Whether `word` is one of `options`, or one with its value (`--band=Release`).
fn is_option<'a>(word: &str, options: impl IntoIterator<Item = &'a &'a str>) -> bool {
    let name = word.split_once('=').map_or(word, |(name, _)| name);
    options.into_iter().any(|option| *option == name)
}

/// `args` with each of `valued` and the band's name after it as one word (`--band=--draft`,
/// which may be given so too): a name may begin with dashes. A word that is one of `options`
/// is no name.
fn joined<'a>(args: &[String], valued: &[&str], options: impl IntoIterator<Item = &'a &'a str> + Clone) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(args.len());
    let mut words = args.iter().peekable();
    while let Some(word) = words.next() {
        match words.next_if(|next| valued.contains(&word.as_str()) && !is_option(next, options.clone())) {
            Some(name) => out.push(format!("{word}={name}")),
            None => out.push(word.clone()),
        }
    }
    out
}

/// The first of `args` that is an option of the board, which `oa pin set` alone takes.
pub fn board_option(args: &[String]) -> Option<&'static str> {
    VALUED.into_iter().chain(BARE).find(|option| args.iter().any(|a| is_option(a, [option])))
}

/// `oa pin set`'s options of the board taken out of `args`: what is left, and what they ask
/// (none where none was given).
pub fn arrange_of(args: &[String]) -> Result<(Vec<String>, Option<PinArrange>), String> {
    // Keep the tree and pin names separate from the options. A misspelled
    // option must stop the set before any part of the pin changes.
    let (head, options) = args.split_at(args.len().min(4));
    let mut rest = head.to_vec();
    let mut given: std::collections::BTreeMap<&str, String> = std::collections::BTreeMap::new();
    let known = VALUED.iter().chain(&BARE).chain(&SET);
    let args = joined(options, &["--band"], known.clone());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        // (Each may be given with its value after `=`: `--hue=teal`.)
        let (name, joined) = word.split_once('=').map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
        if let Some(flag) = VALUED.iter().find(|f| **f == name) {
            // (A band of no name is none: `--band ""` takes the pin out of its band.)
            let value = joined.or_else(|| words.next().map(String::as_str).filter(|v| !v.starts_with("--"))).filter(|v| !v.is_empty() || *flag == "--band");
            let value = value.ok_or_else(|| format!("{flag} wants a value after it"))?;
            if given.insert(flag, value.to_owned()).is_some() {
                return Err(format!("{flag} is given twice"));
            }
        } else if let Some(flag) = BARE.iter().find(|f| **f == name) {
            if joined.is_some() {
                return Err(format!("{flag} takes no value"));
            }
            if given.insert(flag, String::new()).is_some() {
                return Err(format!("{flag} is given twice"));
            }
        } else if SET.contains(&word.as_str()) {
            rest.push(word.clone());
            if name != "--no-look" {
                let value = words.next().filter(|v| !is_option(v, known.clone())).ok_or_else(|| format!("{name} wants a value after it"))?;
                rest.push(value.clone());
            }
        } else {
            return Err(format!("Unknown option {name:?} for oa pin set. Nothing was sent."));
        }
    }
    if given.is_empty() {
        return Ok((rest, None));
    }
    let places: Vec<&str> = ["--first", "--last", "--by-date", "--before", "--after"].into_iter().filter(|f| given.contains_key(f)).collect();
    if places.len() > 1 {
        return Err(format!("{} and {}: give one place on the board", places[0], places[1]));
    }
    let at = match places.first() {
        Some(&"--first") => Some(PinAt::First),
        Some(&"--last") => Some(PinAt::Last),
        Some(&"--by-date") => Some(PinAt::ByDate),
        Some(&"--before") => given.remove("--before").map(PinAt::Before),
        Some(&"--after") => given.remove("--after").map(PinAt::After),
        _ => None,
    };
    let mut take = |flag: &str| given.remove(flag);
    Ok((rest, Some(PinArrange { band: take("--band"), at, emphasis: take("--emphasis"), hue: take("--hue"), density: take("--density") })))
}

fn print_outline(outline: &Outline, counted: bool) {
    if outline.groups.is_empty() {
        println!("no pins (make one with: oa pin set TREE NAME --view JSON --data JSON)");
    }
    for group in &outline.groups {
        let count = group.pins.len();
        let heading = match (&group.band, group.resolved) {
            (_, true) => format!("Resolved ({count})"),
            (Some(band), false) => format!("{band} ({count}){}", if group.folded { ", starts folded" } else { "" }),
            (None, false) => format!("No band ({count})"),
        };
        println!("{heading}");
        for pin in &group.pins {
            let mut marks: Vec<String> = Vec::new();
            marks.extend(pin.emphasis.clone());
            marks.extend(pin.hue.as_ref().map(|h| format!("hue {h}")));
            marks.extend(pin.density.clone());
            if pin.wide {
                marks.push("wide".into());
            }
            if pin.folded {
                marks.push("folded".into());
            }
            marks.push(format!("changed {}", crate::cli::ago(pin.changed_at)));
            if let Some(r) = &pin.resolved {
                marks.push(format!("resolved by {} {}", r.by, crate::cli::ago(r.at)));
            }
            if pin.comments > 0 {
                let new = if counted && pin.new_comments > 0 { format!(", {} new", pin.new_comments) } else { String::new() };
                let resolved = if pin.thread_resolved { ", thread resolved" } else { "" };
                marks.push(format!("{} comment{}{new}{resolved}", pin.comments, if pin.comments == 1 { "" } else { "s" }));
            }
            println!("  {:<20} {}  owner={}  {}", pin.name, pin.title, pin.owner, marks.join(" · "));
            for w in &pin.waiting {
                println!("      asks the person: {w}");
            }
            for s in &pin.sections {
                let mark = s.mark.as_ref().map(|m| format!(" [{m}]")).unwrap_or_default();
                let id = s.id.as_ref().map(|i| format!(" ({i})")).unwrap_or_default();
                let folded = if s.folded { ", folded" } else { "" };
                println!("      § {}{mark}{id}{folded}", s.title);
            }
        }
    }
}

/// What a receipt says, in a line.
fn receipt_words(state: ReceiptState, to: &str, why: Option<&str>) -> String {
    match state {
        ReceiptState::Delivered => format!("delivered to {to}"),
        ReceiptState::Waiting => format!("waiting for {to} to finish its step"),
        ReceiptState::Kept => format!("kept for {to}, which isn’t running"),
        ReceiptState::NotDelivered => match why {
            Some(LEFT) => format!("not delivered: {to} has left the project"),
            Some(TAKES_NO_WORDS) => format!("not delivered: {to} is a command and takes no messages"),
            Some(why) => format!("not delivered to {to}: {why}"),
            None => format!("not delivered to {to}"),
        },
    }
}

fn print_threads(threads: &[PinThreadFull], reader: Option<&Reader>, only_new: bool) {
    if threads.is_empty() {
        println!("{}", if only_new { "no new comments" } else { "no comments" });
    }
    for thread in threads {
        let summary = thread.summary();
        let new = reader.map_or(0, |r| summary.new_for(r));
        let state = match &thread.resolved {
            Some(r) => format!("resolved by {} {}", r.by, crate::cli::ago(r.at)),
            None => "open".to_owned(),
        };
        let size = summary.size();
        let new_said = if new > 0 { format!(", {new} new") } else { String::new() };
        println!("{} “{}”: {size} comment{}{new_said}, {state}", thread.pin, thread.title, if size == 1 { "" } else { "s" });
        for c in shown(thread, reader, only_new) {
            if c.deleted.is_some() {
                println!("  #{} {} deleted this comment", c.id, c.by);
                continue;
            }
            let edited = if c.edited.is_some() { ", edited" } else { "" };
            println!("  #{} {} ({}) {}{edited}:", c.id, c.by, c.role, crate::cli::ago(c.at));
            for line in c.text.lines() {
                println!("    {line}");
            }
            for r in &c.receipts {
                println!("    ({})", receipt_words(r.state, &r.to, r.why.as_deref()));
            }
        }
    }
}
