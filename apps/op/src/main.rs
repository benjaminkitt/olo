//! `op`, 1Password's command-line tool, answered by Olo's Passwords
//! (installed as `olo-op`, with an `op` link beside it while
//! Preferences ▸ Security allows it). Scripts written for 1Password's
//! `op` work unchanged: `op read`, `op inject`, `op run`, `op item get`,
//! `list`, `create`, `edit`, `delete`, `move` and `template`, `op document
//! get`, `list` and `delete`, `op vault list`, `op whoami`, `op account
//! list` and `op signin`, in human and JSON formats, with 1Password's
//! flags and assignment statements. A change is asked about in
//! Passwords on its own (each, or until it locks).
//!
//! Everything comes from the running Passwords app over the keychain
//! socket. Passwords starts if it isn't running, asks to be unlocked if
//! it's locked, and asks the person to allow each terminal session the
//! first time `op` reaches for a secret, as 1Password's app does.

mod desktop;
mod text;

use std::{
    collections::HashMap,
    ffi::OsString,
    io::{IsTerminal, Read, Write},
    process::ExitCode,
    time::Duration,
};

use olo_keychain::{Assignment, CallError, CliQuery, ItemChange, Request, Response};
use serde_json::Value;

/// What `op --version` says (the 1Password CLI release we behave like).
const VERSION: &str = "2.32.0";

enum Fail {
    /// What op says on stderr before it ends with 1.
    Says(String),
    /// The reader of op's output has gone. op ends as a program whose
    /// output was cut off does, with 141 (SIGPIPE's), saying nothing and
    /// filing no crash report, once what it holds has been dropped.
    Closed,
}

impl<T: std::fmt::Display> From<T> for Fail {
    fn from(e: T) -> Self {
        Fail::Says(e.to_string())
    }
}

type Result<T> = std::result::Result<T, Fail>;

fn main() -> ExitCode {
    olo_crash::install();
    let args = std::env::args_os().skip(1).map(|arg| arg.into_string().map_err(|_| Fail::Says("op requires UTF-8 arguments".into()))).collect::<Result<_>>();
    match args.and_then(run) {
        Ok(code) => code,
        Err(Fail::Closed) => ExitCode::from(141),
        Err(Fail::Says(message)) => {
            say_error(&message);
            ExitCode::from(1)
        }
    }
}

/// Writes `message` to stderr as op's errors look: `[ERROR] date time
/// message`.
fn say_error(message: &str) {
    let now = chrono::Local::now().format("%Y/%m/%d %H:%M:%S");
    // (If stderr fails too, the exit status is all op can give.)
    let _ = writeln!(std::io::stderr(), "[ERROR] {now} {message}");
}

/// The arguments: the command's words and its flags (`--name value`,
/// `--name=value`, `-x value`), the global ones included.
#[derive(Default)]
struct Args {
    words: Vec<String>,
    flags: Vec<(String, Option<String>)>,
    switches: HashMap<String, bool>,
    /// After `--` (`op run -- command`).
    rest: Vec<String>,
}

/// A switch is true on its own. An explicit value follows an equals sign.
const SWITCHES: &[&str] = &[
    "reveal",
    "otp",
    "force",
    "no-newline",
    "no-masking",
    "raw",
    "help",
    "version",
    "debug",
    "no-color",
    "iso-timestamps",
    "cache",
    "include-archive",
    "all",
    "favorite",
    "long",
    "dry-run",
    "archive",
    "no-warning",
    "strict",
];

/// Only these options can take the next argument as their value.
const VALUE_FLAGS: &[&str] = &[
    "account",
    "format",
    "vault",
    "current-vault",
    "destination-vault",
    "categories",
    "category",
    "fields",
    "tags",
    "template",
    "title",
    "url",
    "env-file",
    "file-mode",
    "in-file",
    "i",
    "out-file",
    "o",
];

impl Args {
    fn parse(argv: Vec<String>) -> Result<Args> {
        let mut a = Args::default();
        let mut it = argv.into_iter();
        while let Some(x) = it.next() {
            if x == "--" {
                a.rest = it.by_ref().collect();
                break;
            }
            let Some(flag) = x.strip_prefix("--").or_else(|| x.strip_prefix('-').filter(|n| !n.is_empty())) else {
                a.words.push(x);
                continue;
            };
            let (name, value) = flag.split_once('=').map_or((flag, None), |(k, v)| (k, Some(v)));
            let name = match name {
                "f" => "force",
                "h" => "help",
                "n" => "no-newline",
                "v" => "version",
                name => name,
            };
            if SWITCHES.contains(&name) {
                let enabled = match value {
                    None => true,
                    Some(v) if v.eq_ignore_ascii_case("true") => true,
                    Some(v) if v.eq_ignore_ascii_case("false") => false,
                    Some(v) if name == "include-archive" && (v == "1" || v.eq_ignore_ascii_case("yes")) => true,
                    Some(v) if name == "include-archive" && (v == "0" || v.eq_ignore_ascii_case("no")) => false,
                    Some(_) => return Err(Fail::Says(format!("--{name} needs true or false"))),
                };
                a.switches.insert(name.to_owned(), enabled);
            } else if matches!(name, "config" | "encoding" | "session") {
                return Err(Fail::Says(format!("Olo's op does not support --{name}.")));
            } else if matches!(name, "generate-password" | "ssh-generate-key") {
                // A recipe or key type is optional. The next word can be an assignment.
                a.flags.push((name.to_owned(), value.map(str::to_owned)));
            } else if VALUE_FLAGS.contains(&name) {
                let value = value.map(str::to_owned).or_else(|| it.next());
                // A missing format can swallow --reveal=false and leave --reveal on.
                if name == "format" && !value.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("human") || v.eq_ignore_ascii_case("json")) {
                    return Err(Fail::Says("--format needs human or json".into()));
                }
                a.flags.push((name.to_owned(), value));
            } else {
                let option = x.split('=').next().unwrap();
                return Err(Fail::Says(format!("unknown option {option}")));
            }
        }
        Ok(a)
    }

    fn enabled(&self, name: &str) -> bool {
        self.switches.get(name).copied().unwrap_or(false)
    }

    fn has(&self, names: &[&str]) -> bool {
        self.flags.iter().any(|(k, _)| names.contains(&k.as_str()))
    }

    fn get(&self, names: &[&str]) -> Option<&str> {
        self.flags.iter().rev().find(|(k, _)| names.contains(&k.as_str())).and_then(|(_, v)| v.as_deref())
    }

    fn all(&self, names: &[&str]) -> Vec<&str> {
        self.flags.iter().filter(|(k, _)| names.contains(&k.as_str())).filter_map(|(_, v)| v.as_deref()).collect()
    }

    fn json(&self) -> bool {
        let format = self.get(&["format"]).map(str::to_string).or_else(|| std::env::var("OP_FORMAT").ok());
        format.is_some_and(|f| f.eq_ignore_ascii_case("json"))
    }
}

fn run(argv: Vec<String>) -> Result<ExitCode> {
    let a = Args::parse(argv)?;
    let words: Vec<&str> = a.words.iter().map(String::as_str).collect();
    // A host's `op`, run here by Rex's bridge (which says so): never a
    // command run here (`op run`), and no file but those the bridge
    // wrote for it (`host_file`). The bridge refuses them too.
    if std::env::var_os("OLO_REX_REMOTE_HOST").is_some() && words.first() == Some(&"run") {
        return Err(Fail::Says("op run isn’t done on the Olo desktop for a host: its command would run there.".into()));
    }
    if a.enabled("version") && words.is_empty() {
        put(format!("{VERSION}\n"))?;
        return Ok(ExitCode::SUCCESS);
    }
    if a.enabled("help") || matches!(words[..], [] | ["help"]) {
        put(HELP)?;
        return Ok(ExitCode::SUCCESS);
    }
    // Help and version work without moving an older installation's settings.
    olo_xdg::legacy::adopt();
    match words[..] {
        ["whoami"] => whoami(&a),
        ["account", "list"] | ["account", "ls"] => account_list(&a),
        ["signin"] | ["account", "add"] => {
            ask(CliQuery::Signin)?;
            Ok(ExitCode::SUCCESS)
        }
        ["signout"] => Ok(ExitCode::SUCCESS),
        ["vault", "list"] | ["vault", "ls"] => vault_list(&a),
        ["vault", "get", vault] => vault_get(&a, vault),
        ["item", "list"] | ["item", "ls"] => item_list(&a),
        ["item", "get", item] => item_get(&a, item),
        ["item", "create", ..] => item_create(&a, &words[2..]),
        ["item", "edit", item, ..] => item_edit(&a, item, &words[3..]),
        ["item", "delete", item] | ["item", "rm", item] => item_delete(&a, item),
        ["item", "unarchive", item] => item_unarchive(&a, item),
        ["item", "move", item] | ["item", "mv", item] => item_move(&a, item),
        ["item", "template", "list"] | ["item", "template", "ls"] => template_list(&a),
        ["item", "template", "get", category] => template_get(&a, category),
        ["document", "get", item] => document_get(&a, item),
        ["document", "list"] | ["document", "ls"] => document_list(&a),
        ["document", "delete", item] | ["document", "rm", item] => item_delete(&a, item),
        ["document", "create", ..] | ["document", "edit", ..] => {
            Err(Fail::Says("Olo’s op can’t make or change documents yet: a file made here isn’t sent to 1Password yet. Add it in 1Password; op document get reads it then.".into()))
        }
        ["read", reference] => read(&a, reference),
        ["inject"] => inject(&a),
        ["run"] => op_run(&a),
        _ => Err(Fail::Says(format!(
            "Olo’s op doesn’t do “{}” (it does: read, inject, run, item get/list/create/edit/delete/unarchive/move/template, document get/list/delete, vault list/get, whoami, account list, signin). Make other changes in Passwords.",
            words.join(" ")
        ))),
    }
}

/// Ask Passwords, starting it if it isn't running.
fn ask(query: CliQuery) -> Result<Value> {
    ask_local(query, false)?.ok_or_else(|| "Passwords isn't set up yet".into())
}

/// None means the host has no local account to consult. A lock,
/// refusal or lost response must never send a lookup to another vault.
fn ask_local(query: CliQuery, local_first: bool) -> Result<Option<Value>> {
    let request = Request::Cli { query };
    let response = match olo_keychain::call(&request) {
        Err(CallError::NotRunning)
            if local_first && std::env::var_os("OLO_KEYCHAIN_SOCKET").is_none() && (std::env::var_os("WAYLAND_DISPLAY").is_none() || olo_xdg::find_program("olo-passwords").is_none()) =>
        {
            return Ok(None);
        }
        Err(CallError::NotRunning) => {
            start_passwords()?;
            let mut last = Err(CallError::NotRunning);
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                last = olo_keychain::call(&request);
                if !matches!(last, Err(CallError::NotRunning)) {
                    break;
                }
            }
            last
        }
        other => other,
    };
    match response.map_err(|e| match e {
        CallError::NotRunning => Fail::Says("Passwords didn’t start".into()),
        e => Fail::Says(e.to_string()),
    })? {
        Response::Cli { ref json } => Ok(Some(json.clone())),
        Response::NotSetUp if local_first => Ok(None),
        Response::Error { ref message } => Err(Fail::Says(message.clone())),
        Response::NotSetUp => Err(Fail::Says("Passwords isn’t set up yet: open Passwords to choose an account".into())),
        Response::Locked => Err(Fail::Says("Passwords is locked".into())),
        _ => Err(Fail::Says("Passwords answered oddly".into())),
    }
}

fn start_passwords() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let program = olo_xdg::find_program("olo-passwords").ok_or("Passwords isn’t installed")?;
    let mut c = std::process::Command::new(program);
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // SAFETY: setsid in the child, before exec, is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn().map_err(|e| format!("couldn’t start Passwords: {e}"))?;
    Ok(())
}

/// Writes an answer to standard output (`put_named`).
fn put(answer: impl AsRef<[u8]>) -> Result<()> {
    put_named(answer.as_ref(), "/dev/stdout")
}

/// Writes `bytes` to standard output and flushes them, so an answer is
/// written whole or op fails, whatever its length or last character. A
/// failure is told as `name`'s, the path standard output was given as.
/// A reader that stopped reading ends op quietly (`Fail::Closed`).
fn put_named(bytes: &[u8], name: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes).and_then(|()| out.flush()).map_err(|e| unwritten(e, name))
}

/// What a write to standard output, given as `name`, that failed with
/// `e` makes op do.
fn unwritten(e: std::io::Error, name: &str) -> Fail {
    match e.kind() {
        std::io::ErrorKind::BrokenPipe => Fail::Closed,
        _ => Fail::Says(format!("{name}: {e}")),
    }
}

fn print_json(v: &Value) -> Result<ExitCode> {
    put(serde_json::to_string_pretty(v)? + "\n")?;
    Ok(ExitCode::SUCCESS)
}

/// Columns, as `op` lays out tables (four spaces between), written to
/// standard output a row at a time once the widths are known.
fn table(head: &[&str], rows: &[Vec<String>]) -> Result<()> {
    let mut width: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            width[i] = width[i].max(c.chars().count());
        }
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut line = |cells: Vec<&str>| {
        let n = cells.len();
        let mut s = String::new();
        for (i, c) in cells.into_iter().enumerate() {
            s.push_str(c);
            if i + 1 < n {
                s.push_str(&" ".repeat(width[i] - c.chars().count() + 4));
            }
        }
        out.write_all(s.trim_end().as_bytes()).and_then(|()| out.write_all(b"\n"))
    };
    let written = line(head.to_vec()).and_then(|()| rows.iter().try_for_each(|r| line(r.iter().map(String::as_str).collect())));
    written.and_then(|()| out.flush()).map_err(|e| unwritten(e, "/dev/stdout"))
}

fn s(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(x) => x.clone(),
        Value::Null => String::new(),
        x => x.to_string(),
    }
}

/// "3 days ago", as `op` says when.
fn ago(stamp: &str) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(stamp) else { return stamp.to_string() };
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    let (n, unit) = match secs {
        s if s < 60 => return "now".into(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s if s < 2_592_000 => (s / 86_400, "day"),
        s if s < 31_536_000 => (s / 2_592_000, "month"),
        s => (s / 31_536_000, "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn accounts() -> Result<Vec<Value>> {
    Ok(ask(CliQuery::Accounts)?.as_array().cloned().unwrap_or_default())
}

/// The account `--account` (or `OP_ACCOUNT`) names, else the first.
fn account(a: &Args) -> Result<Value> {
    let list = accounts()?;
    let want = a.get(&["account"]).map(str::to_string).or_else(|| std::env::var("OP_ACCOUNT").ok());
    let found = match &want {
        Some(w) => list
            .iter()
            .find(|x| ["url", "email", "account_uuid", "user_uuid"].iter().any(|k| s(x, k).eq_ignore_ascii_case(w)) || s(x, "url").split('.').next().is_some_and(|sub| sub.eq_ignore_ascii_case(w))),
        None => list.first(),
    };
    found.cloned().ok_or_else(|| Fail::Says(format!("account \"{}\" isn’t one Passwords knows", want.unwrap_or_default())))
}

fn whoami(a: &Args) -> Result<ExitCode> {
    let acc = account(a)?;
    if a.json() {
        let v = serde_json::json!({
            "url": s(&acc, "url"), "email": s(&acc, "email"), "user_uuid": s(&acc, "user_uuid"),
            "account_uuid": s(&acc, "account_uuid"), "user_type": "HUMAN",
        });
        return print_json(&v);
    }
    put(format!("URL:        {}\nEmail:      {}\nUser ID:    {}\nUser Type:  HUMAN\n", s(&acc, "url"), s(&acc, "email"), s(&acc, "user_uuid")))?;
    Ok(ExitCode::SUCCESS)
}

fn account_list(a: &Args) -> Result<ExitCode> {
    let list = accounts()?;
    if a.json() {
        return print_json(&Value::Array(list));
    }
    let rows: Vec<Vec<String>> = list.iter().map(|x| vec![s(x, "url"), s(x, "email"), s(x, "user_uuid")]).collect();
    table(&["URL", "EMAIL", "USER ID"], &rows)?;
    Ok(ExitCode::SUCCESS)
}

fn vault_list(a: &Args) -> Result<ExitCode> {
    let v = ask(CliQuery::Vaults)?;
    if a.json() {
        return print_json(&v);
    }
    let rows: Vec<Vec<String>> = v.as_array().into_iter().flatten().map(|x| vec![s(x, "id"), s(x, "name")]).collect();
    table(&["ID", "NAME"], &rows)?;
    Ok(ExitCode::SUCCESS)
}

fn vault_get(a: &Args, key: &str) -> Result<ExitCode> {
    let v = ask(CliQuery::Vaults)?;
    let vault = v
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| s(x, "id") == key || s(x, "name").eq_ignore_ascii_case(key))
        .cloned()
        .ok_or_else(|| Fail::Says(format!("\"{key}\" isn't a vault in this account")))?;
    if a.json() {
        return print_json(&vault);
    }
    put(format!("ID:                   {}\nName:                 {}\nContent Version:      {}\n", s(&vault, "id"), s(&vault, "name"), s(&vault, "content_version")))?;
    Ok(ExitCode::SUCCESS)
}

fn include_archive(a: &Args) -> bool {
    if let Some(&include) = a.switches.get("include-archive") {
        return include;
    }
    env("OP_INCLUDE_ARCHIVE").is_some_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0" | "no"))
}

fn item_list(a: &Args) -> Result<ExitCode> {
    let v = ask(CliQuery::Items { vault: a.get(&["vault"]).map(str::to_string), include_archive: include_archive(a) })?;
    let split = |names: &[&str]| -> Vec<String> { a.all(names).iter().flat_map(|x| x.split(',')).map(|x| x.trim().to_ascii_uppercase().replace(' ', "_")).filter(|x| !x.is_empty()).collect() };
    let (categories, tags) = (split(&["categories"]), split(&["tags"]));
    let items: Vec<Value> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| categories.is_empty() || categories.contains(&s(x, "category")))
        .filter(|x| tags.is_empty() || x["tags"].as_array().is_some_and(|t| t.iter().any(|t| tags.contains(&t.as_str().unwrap_or("").to_ascii_uppercase().replace(' ', "_")))))
        .cloned()
        .collect();
    if a.json() {
        return print_json(&Value::Array(items));
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|x| {
            let mut vault = s(&x["vault"], "name");
            if s(x, "state").eq_ignore_ascii_case("ARCHIVED") {
                vault.push_str(" (archived)");
            }
            vec![s(x, "id"), s(x, "title"), vault, ago(&s(x, "updated_at"))]
        })
        .collect();
    table(&["ID", "TITLE", "VAULT", "EDITED"], &rows)?;
    Ok(ExitCode::SUCCESS)
}

/// The fields `--fields` names: labels or ids, `label=…`, `type=…`.
fn chosen<'a>(item: &'a Value, spec: &str) -> Vec<&'a Value> {
    let fields: Vec<&Value> = item["fields"].as_array().into_iter().flatten().collect();
    let mut out = Vec::new();
    for want in spec.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        let (key, value) = match want.split_once('=') {
            Some(("type", t)) => ("type", t),
            Some(("label", l)) => ("label", l),
            _ => ("label", want),
        };
        for f in &fields {
            let hit = match key {
                "type" => s(f, "type").eq_ignore_ascii_case(value),
                _ => s(f, "label").eq_ignore_ascii_case(value) || s(f, "id") == value,
            };
            if hit && !out.iter().any(|o: &&Value| std::ptr::eq(*o, *f)) {
                out.push(*f);
            }
        }
    }
    out
}

/// Passwords assigns the PASSWORD purpose by field ID, even if a
/// template sets the type to STRING. Keep new types hidden until we
/// know what they hold.
fn concealed(f: &Value) -> bool {
    if f["purpose"] == "PASSWORD" {
        return true;
    }
    !matches!(f["type"].as_str(), Some("STRING" | "CREDIT_CARD_TYPE" | "PHONE" | "URL" | "EMAIL" | "REFERENCE" | "MENU" | "MONTH_YEAR" | "ADDRESS" | "DATE"))
}

fn field_value(field: &Value, reveal: bool, saved_id: Option<&str>) -> String {
    if reveal || !concealed(field) {
        s(field, "value")
    } else if let Some(id) = saved_id.filter(|id| !id.is_empty()) {
        format!("[use 'op item get {id} --reveal' to reveal]")
    } else {
        "[concealed]".into()
    }
}

fn item_get(a: &Args, key: &str) -> Result<ExitCode> {
    let item = ask(CliQuery::Item { vault: a.get(&["vault"]).map(str::to_string), item: key.to_string(), include_archive: include_archive(a) })?;
    if a.enabled("otp") {
        let code = item["fields"].as_array().into_iter().flatten().find_map(|f| f["totp"].as_str().map(str::to_string));
        put(code.ok_or_else(|| Fail::Says(format!("\"{}\" has no one-time password", s(&item, "title"))))? + "\n")?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(spec) = a.get(&["fields"]) {
        let fields = chosen(&item, spec);
        if a.json() {
            return print_json(&match &fields[..] {
                [one] => (*one).clone(),
                many => Value::Array(many.iter().map(|f| (*f).clone()).collect()),
            });
        }
        let reveal = a.enabled("reveal");
        let values: Vec<String> = fields.iter().map(|f| field_value(f, reveal, item["id"].as_str())).collect();
        put(values.join(",") + "\n")?;
        return Ok(ExitCode::SUCCESS);
    }
    print_item(a, &item, false)
}

/// An item as `op item get` prints it (`op item create`, `edit` and
/// `move` print what they made so too).
fn print_item(a: &Args, item: &Value, preview: bool) -> Result<ExitCode> {
    if a.json() {
        return print_json(item);
    }
    let mut out = format!(
        "ID:          {}\nTitle:       {}\nVault:       {} ({})\nCreated:     {}\nUpdated:     {}\nFavorite:    false\nVersion:     {}\nCategory:    {}\n",
        s(item, "id"),
        s(item, "title"),
        s(&item["vault"], "name"),
        s(&item["vault"], "id"),
        ago(&s(item, "created_at")),
        ago(&s(item, "updated_at")),
        s(item, "version"),
        s(item, "category"),
    );
    let fields: Vec<&Value> = item["fields"].as_array().into_iter().flatten().collect();
    // A preview of an edit still has the saved item's ID. Looking it up
    // would show the old fields.
    let saved_id = item["id"].as_str().filter(|_| !preview);
    let reveal = a.enabled("reveal");
    let show = |f: &Value| field_value(f, reveal, saved_id);
    let loose: Vec<&&Value> = fields.iter().filter(|f| f["section"].is_null() && !s(f, "value").is_empty()).collect();
    if !loose.is_empty() {
        out.push_str("Fields:\n");
        for f in loose {
            row(&mut out, &s(f, "label"), &show(f));
        }
    }
    for sec in item["sections"].as_array().into_iter().flatten() {
        let inside: Vec<&&Value> = fields.iter().filter(|f| s(&f["section"], "id") == s(sec, "id")).collect();
        if inside.is_empty() {
            continue;
        }
        out += &format!("{}:\n", s(sec, "label"));
        for f in inside {
            row(&mut out, &s(f, "label"), &show(f));
        }
    }
    if let Some(urls) = item["urls"].as_array().filter(|u| !u.is_empty()) {
        out.push_str("URLs:\n");
        for u in urls {
            let primary = if u["primary"].as_bool() == Some(true) { " (primary)" } else { "" };
            row(&mut out, &s(u, "label"), &format!("{}{primary}", s(u, "href")));
        }
    }
    put(out)?;
    Ok(ExitCode::SUCCESS)
}

/// Whether standard input is a pipe or a file, which `op item edit`
/// takes a template from without `-` (as 1Password's does): not a
/// terminal, nor /dev/null, so a script whose input is left open never
/// waits on it.
fn piped_in() -> bool {
    if std::io::stdin().is_terminal() {
        return false;
    }
    // SAFETY: fstat on our own standard input, into a zeroed stat.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(0, &mut st) }) == 0 && matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFREG)
}

/// The template `--template FILE` names, or one on standard input
/// (`piped`); not both, as 1Password's `op` says.
fn template_given(a: &Args, piped: bool) -> Result<Option<Value>> {
    let file = a.get(&["template"]);
    if a.has(&["template"]) && file.is_none_or(str::is_empty) {
        return Err(Fail::Says("--template needs a file name".into()));
    }
    if file.is_some() && piped {
        return Err(Fail::Says("You can’t use both piping and the --template flag in the same command.".into()));
    }
    let text = match file {
        Some(path) => std::fs::read_to_string(host_file(path)?).map_err(|e| Fail::Says(format!("couldn’t read the template {path}: {e}")))?,
        None if piped => {
            let mut t = String::new();
            std::io::stdin().read_to_string(&mut t)?;
            t
        }
        None => return Ok(None),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text).map(Some).map_err(|e| Fail::Says(format!("the template isn’t JSON: {e}")))
}

/// What `op item create` and `edit` were asked: their flags and
/// assignment statements, over a template.
fn change(a: &Args, words: &[&str], template: Option<Value>) -> Result<ItemChange> {
    let assignments = words.iter().map(|w| Assignment::parse(w).map_err(Fail::Says)).collect::<Result<Vec<_>>>()?;
    let last = |name: &str| a.flags.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    Ok(ItemChange {
        template,
        category: a.get(&["category"]).map(str::to_owned),
        title: a.get(&["title"]).map(str::to_owned),
        url: a.get(&["url"]).map(str::to_owned),
        tags: last("tags").map(|v| v.unwrap_or_default().split(',').map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect()),
        favorite: a.switches.get("favorite").copied(),
        generate_password: last("generate-password").map(Option::unwrap_or_default),
        ssh_generate_key: last("ssh-generate-key").map(Option::unwrap_or_default),
        assignments,
    })
}

fn item_create(a: &Args, words: &[&str]) -> Result<ExitCode> {
    let (piped, words) = match words {
        ["-", rest @ ..] => (true, rest),
        _ => (false, words),
    };
    let change = change(a, words, template_given(a, piped)?)?;
    let dry_run = a.enabled("dry-run");
    let item = ask(CliQuery::Create { vault: a.get(&["vault"]).map(str::to_string), change, dry_run })?;
    print_item(a, &item, dry_run)
}

fn item_edit(a: &Args, key: &str, words: &[&str]) -> Result<ExitCode> {
    let change = change(a, words, template_given(a, a.get(&["template"]).is_none() && piped_in())?)?;
    let dry_run = a.enabled("dry-run");
    let item = ask(CliQuery::Edit { vault: a.get(&["vault"]).map(str::to_string), item: key.to_string(), change, dry_run, include_archive: include_archive(a) })?;
    print_item(a, &item, dry_run)
}

/// `op item delete` (and `op document delete`): the item, or (`-`) each
/// one standard input names.
fn item_delete(a: &Args, key: &str) -> Result<ExitCode> {
    let keys = if key == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        items_named(&text)
    } else {
        vec![key.to_string()]
    };
    let inc = include_archive(a);
    for item in keys {
        ask(CliQuery::Delete { vault: a.get(&["vault"]).map(str::to_string), item, archive: a.enabled("archive"), include_archive: inc })?;
    }
    Ok(ExitCode::SUCCESS)
}

fn item_unarchive(a: &Args, key: &str) -> Result<ExitCode> {
    let item = ask(CliQuery::Unarchive { vault: a.get(&["vault"]).map(str::to_string), item: key.to_string() })?;
    print_item(a, &item, false)
}

/// The items standard input names, as 1Password's `op` reads them: JSON
/// objects with an id (one, a list, or one after another, as `op item
/// list --format json` gives them), else one name or id a line.
fn items_named(text: &str) -> Vec<String> {
    let values: Vec<Value> = serde_json::Deserializer::from_str(text).into_iter::<Value>().collect::<std::result::Result<_, _>>().unwrap_or_default();
    let ids: Vec<String> = values
        .iter()
        .flat_map(|v| match v {
            Value::Array(list) => list.clone(),
            v => vec![v.clone()],
        })
        .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    if !ids.is_empty() {
        return ids;
    }
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
}

fn item_move(a: &Args, key: &str) -> Result<ExitCode> {
    let to = a.get(&["destination-vault"]).ok_or_else(|| Fail::Says("Give the vault to move it to: --destination-vault VAULT".into()))?;
    let item = ask(CliQuery::Move { vault: a.get(&["current-vault", "vault"]).map(str::to_string), item: key.to_string(), to: to.to_string(), include_archive: include_archive(a) })?;
    print_item(a, &item, false)
}

fn template_list(a: &Args) -> Result<ExitCode> {
    let v = ask(CliQuery::Template { category: None })?;
    if a.json() {
        return print_json(&v);
    }
    let rows: Vec<Vec<String>> = v.as_array().into_iter().flatten().map(|t| vec![s(t, "uuid"), s(t, "name")]).collect();
    table(&["UUID", "NAME"], &rows)?;
    Ok(ExitCode::SUCCESS)
}

/// `--file-mode`: octal, at most 0777, and 0600 unless given. Only a
/// file written with `--out-file` takes it, as in 1Password's op.
fn file_mode(a: &Args) -> Result<u32> {
    if !a.has(&["file-mode"]) {
        return Ok(0o600);
    }
    let Some(given) = a.get(&["file-mode"]) else {
        return Err(Fail::Says("--file-mode needs a mode (as 0600)".into()));
    };
    u32::from_str_radix(given.trim_start_matches("0o"), 8).ok().filter(|&mode| mode <= 0o777).ok_or_else(|| Fail::Says(format!("“{given}” isn’t a file mode (as 0600)")))
}

fn template_get(a: &Args, category: &str) -> Result<ExitCode> {
    let output = Output::claim(a, Unforced::Asked)?;
    let v = ask(CliQuery::Template { category: Some(category.to_string()) })?;
    let text = serde_json::to_string_pretty(&v)? + "\n";
    match output {
        Some(output) => output.write(text.as_bytes())?,
        None => put(text)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// A missing content field is a broken reply. Only an explicit empty
/// string authorizes writing a zero-byte file.
fn file_bytes(file: &Value) -> Result<Vec<u8>> {
    use base64::Engine;
    if let Some(pending) = file.get("pending") {
        return Err(pending.as_str().filter(|s| !s.is_empty()).unwrap_or("Passwords returned an invalid file status").into());
    }
    let content = file["content"].as_str().ok_or("Passwords returned no file content")?;
    base64::engine::general_purpose::STANDARD.decode(content).map_err(|e| Fail::Says(format!("Passwords sent invalid file content: {e}")))
}

fn document_get(a: &Args, key: &str) -> Result<ExitCode> {
    let output = Output::claim(a, Unforced::Empty)?;
    let v = ask(CliQuery::DocumentGet { vault: a.get(&["vault"]).map(str::to_string), item: key.to_string(), include_archive: include_archive(a) })?;
    let bytes = file_bytes(&v)?;
    let force = a.enabled("force");
    match output {
        Some(output) => output.write(&bytes)?,
        None => {
            if std::io::stdout().is_terminal() && !force && std::str::from_utf8(&bytes).is_err() {
                return Err(Fail::Says("The document isn’t text: save it with --out-file FILE, or print it anyway with --force".into()));
            }
            put(&bytes)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn document_list(a: &Args) -> Result<ExitCode> {
    let v = ask(CliQuery::Documents { vault: a.get(&["vault"]).map(str::to_string), include_archive: include_archive(a) })?;
    if a.json() {
        return print_json(&v);
    }
    let rows: Vec<Vec<String>> = v.as_array().into_iter().flatten().map(|x| vec![s(x, "id"), s(x, "title"), s(&x["vault"], "name"), ago(&s(x, "updated_at"))]).collect();
    table(&["ID", "TITLE", "VAULT", "EDITED"], &rows)?;
    Ok(ExitCode::SUCCESS)
}

/// A field under its heading: "  label:      value".
fn row(out: &mut String, label: &str, value: &str) {
    *out += &format!("  {:<11} {value}\n", format!("{label}:"));
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The environment.
struct Environment {
    /// Its variables that are text.
    text: Vec<(String, String)>,
    /// Those that aren't, which can hold no reference and go to a command
    /// as they are.
    other: Vec<(OsString, OsString)>,
}

fn environment() -> Environment {
    let mut env = Environment { text: Vec::new(), other: Vec::new() };
    for (key, value) in std::env::vars_os() {
        match (key.into_string(), value.into_string()) {
            (Ok(key), Ok(value)) => env.text.push((key, value)),
            (key, value) => env.other.push((key.map_or_else(|k| k, OsString::from), value.map_or_else(|v| v, OsString::from))),
        }
    }
    env
}

enum Lookup {
    Field(String),
    Attachment,
    Missing,
}

fn check_reference(name: &str) -> Result<()> {
    let r = onepassword::reference::validate(name)?;
    if r.openssh && !matches!(r.attribute, None | Some(onepassword::reference::Attribute::Value)) {
        return Err("op: ssh-format requires the value of an SSH key".into());
    }
    Ok(())
}

fn local_values(references: &[String], local_first: bool) -> Result<Vec<Lookup>> {
    if local_first {
        // With no local store there is no Passwords process to reject
        // malformed references before they leave this host.
        for name in references {
            check_reference(name)?;
        }
    }
    let query = CliQuery::Resolve { references: references.to_owned(), local_first };
    let Some(reply) = ask_local(query, local_first)? else {
        return Ok(references.iter().map(|_| Lookup::Missing).collect());
    };
    let Value::Array(values) = reply else { return Err("Passwords returned an invalid reference list".into()) };
    if values.len() != references.len() {
        return Err("Passwords didn't return one result for each reference".into());
    }
    values
        .into_iter()
        .map(|value| match value {
            Value::String(text) => Ok(Lookup::Field(text)),
            Value::Null if local_first => Ok(Lookup::Missing),
            Value::Object(ref map) if local_first && map.len() == 1 && value["attachment"] == true => Ok(Lookup::Attachment),
            _ => Err("Passwords returned an invalid field value".into()),
        })
        .collect()
}

fn resolve(a: &Args, references: Vec<String>) -> Result<Vec<String>> {
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let local = local_values(&references, desktop::local_first(a))?;
    let mut missing = Vec::new();
    for (value, name) in local.iter().zip(&references) {
        match value {
            Lookup::Field(_) => (),
            Lookup::Attachment => return Err("op: use op read to retrieve an attachment".into()),
            Lookup::Missing => missing.push(name.as_str()),
        }
    }
    let mut remote = if missing.is_empty() { Vec::new() } else { desktop::fields(&missing)? }.into_iter();
    local
        .into_iter()
        .map(|value| match value {
            Lookup::Field(text) => Ok(text),
            Lookup::Missing => remote.next().ok_or_else(|| "op: the desktop left a reference unanswered".into()),
            Lookup::Attachment => unreachable!(),
        })
        .collect()
}

/// A file `op` reads or writes, where a host's `op` may: anywhere for
/// this computer's own; for a host's (run by Rex's bridge) only in the
/// folder the bridge made for it, `OLO_REX_OP_DIR`.
fn host_file(path: &str) -> Result<&str> {
    if std::env::var_os("OLO_REX_REMOTE_HOST").is_none() {
        return Ok(path);
    }
    let dir = std::env::var_os("OLO_REX_OP_DIR").map(std::path::PathBuf::from);
    let inside = dir.is_some_and(|d| {
        let p = std::path::Path::new(path);
        p.is_absolute() && p.starts_with(&d) && !p.components().any(|c| c == std::path::Component::ParentDir)
    });
    if inside { Ok(path) } else { Err(Fail::Says(format!("{path} is a file of the Olo desktop, not this host’s: not read or written for a host"))) }
}

/// Which file `--out-file` may replace without `--force`.
#[derive(Clone, Copy)]
enum Unforced {
    /// One the person agrees to on a terminal; none otherwise.
    Asked,
    /// Only an empty one, as 1Password's `document get`.
    Empty,
}

/// What op may find at the output's path when it writes it.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    /// Nothing: the name was free, so a file made there meanwhile is kept.
    Nothing,
    /// Anything: `--force`, or the person agreed.
    Anything,
    /// The empty file that was there, still empty.
    Empty,
    /// The device or pipe that was there (its device and inode numbers,
    /// following links), still the same one, written as it is.
    Device { dev: u64, ino: u64 },
    /// Our own standard output (`/dev/stdout`).
    Stdout,
}

/// The file `--out-file` names, checked before Passwords is asked.
struct Output {
    path: String,
    mode: u32,
    over: Over,
}

impl Output {
    /// The output `a` names, if any: its mode, and what may be at its path
    /// when it is written. A file there is replaced with `--force`, or as
    /// `unforced` says. A device or pipe is written into, with or without
    /// `--force`, since nothing there is replaced. A folder or a socket is
    /// never written, nor a path op may not write: a device it can't
    /// write, a file in a folder it can't make files in, or a folder that
    /// isn't there named as one (`missing/`). Any error here comes before
    /// Passwords is asked, and before the person is asked on a terminal.
    fn claim(a: &Args, unforced: Unforced) -> Result<Option<Output>> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if !a.has(&["out-file", "o"]) {
            return Ok(None);
        }
        let Some(path) = a.get(&["out-file", "o"]).filter(|path| !path.is_empty()) else {
            return Err(Fail::Says("--out-file needs a file name".into()));
        };
        let path = host_file(path)?;
        let mode = file_mode(a)?;
        let output = |over| Ok(Some(Output { path: path.to_string(), mode, over }));
        if matches!(path, "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1") {
            return output(Over::Stdout);
        }
        let found = match std::fs::symlink_metadata(path) {
            Ok(found) => Some(found),
            // (`missing/` and `missing/.` name a folder, not a free file
            // name: their parent is `.`, where a draft would be made.)
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.ends_with('/') && !path.ends_with("/.") => None,
            Err(e) => return Err(Fail::Says(format!("{path}: {e}"))),
        };
        // (Not a link to one, which is replaced like any link; a path
        // ending in `/` is the folder it leads to.)
        if found.as_ref().is_some_and(|found| found.is_dir()) {
            return Err(Fail::Says(format!("{path} is a folder")));
        }
        // (What a link leads to counts here.)
        let target = found.as_ref().and_then(|_| std::fs::metadata(path).ok());
        if target.as_ref().is_some_and(|m| m.file_type().is_socket()) {
            return Err(Fail::Says(format!("{path} is a socket")));
        }
        let device = target.filter(|m| m.file_type().is_fifo() || m.file_type().is_char_device() || m.file_type().is_block_device()).map(|m| Over::Device { dev: m.dev(), ino: m.ino() });
        if let Some(device) = device {
            may_write(std::path::Path::new(path), libc::W_OK).map_err(|e| Fail::Says(format!("{path}: {e}")))?;
            return output(device);
        }
        // (The draft is made in the file's folder, then takes its name.)
        let folder = std::path::Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        may_write(folder, libc::W_OK | libc::X_OK).map_err(|e| Fail::Says(format!("{path}: {e}")))?;
        if a.enabled("force") {
            return output(Over::Anything);
        }
        let Some(found) = found else { return output(Over::Nothing) };
        match unforced {
            // (As 1Password's: never over a file with something in it.)
            Unforced::Empty if found.is_file() && found.len() == 0 => output(Over::Empty),
            Unforced::Empty if found.is_file() => Err(Fail::Says(format!("{path} already exists and isn’t empty: the document isn’t saved over it (--force does)"))),
            Unforced::Empty => Err(Fail::Says(format!("{path} already exists: the document isn’t saved over it (--force does)"))),
            Unforced::Asked => {
                if !std::io::stdin().is_terminal() {
                    return Err(Fail::Says(format!("{path} already exists: use --force to replace it")));
                }
                if !agreed(path)? {
                    return Err(Fail::Says("not replaced".into()));
                }
                output(Over::Anything)
            }
        }
    }

    /// Writes `bytes`. A file is first written as a private draft beside
    /// it, which gets exactly the mode before any byte goes in. The draft
    /// then takes the path's place, so a wider file that was there keeps
    /// none of its permissions, the umask takes no bits away, and a link
    /// is replaced rather than written through. A file that came to a
    /// free name meanwhile, or that gained bytes when only an empty one
    /// may be replaced, is kept, and op fails.
    fn write(&self, bytes: &[u8]) -> Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match self.over {
            Over::Stdout => return put_named(bytes, &self.path),
            Over::Device { dev, ino } => {
                use std::os::unix::fs::MetadataExt;
                // (Opened with no O_CREAT or O_TRUNC, so a file put there
                // meanwhile is untouched until its kind is checked.)
                let mut file = std::fs::OpenOptions::new().write(true).open(&self.path).map_err(|e| self.failed(e))?;
                if !file.metadata().is_ok_and(|m| m.dev() == dev && m.ino() == ino && !m.is_file() && !m.is_dir()) {
                    return Err(Fail::Says(format!("{} changed while Passwords answered: nothing was written to it", self.path)));
                }
                return file.write_all(bytes).map_err(|e| self.failed(e));
            }
            Over::Nothing | Over::Anything | Over::Empty => {}
        }
        let target = std::path::Path::new(&self.path);
        let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        // (A name of its own, however long the output's is.)
        let (draft, mut file) = (0..100)
            .find_map(|n| {
                let draft = dir.join(format!(".op-{}-{n}", std::process::id()));
                match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft) {
                    Ok(file) => Some(Ok((draft, file))),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(e)),
                }
            })
            .unwrap_or_else(|| Err(std::io::ErrorKind::AlreadyExists.into()))
            .map_err(|e| Fail::Says(format!("{}: {e}", self.path)))?;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(self.mode)).and_then(|()| file.write_all(bytes)) {
            let _ = std::fs::remove_file(&draft);
            return Err(self.failed(e));
        }
        match self.over {
            Over::Nothing => self.publish_new(&draft, target),
            Over::Empty => self.publish_over_empty(&draft, &file, bytes, target),
            _ => std::fs::rename(&draft, target).map_err(|e| {
                let _ = std::fs::remove_file(&draft);
                self.failed(e)
            }),
        }
    }

    /// An error writing the output, after its path.
    fn failed(&self, e: std::io::Error) -> Fail {
        Fail::Says(format!("{}: {e}", self.path))
    }

    /// Whether the output is our standard output, where no path is printed.
    fn is_stdout(&self) -> bool {
        self.over == Over::Stdout
    }

    /// The draft at a name that was free, keeping any file made there
    /// meanwhile: renamed with RENAME_NOREPLACE, or linked where the file
    /// system can't do that. Where it can do neither, op refuses.
    fn publish_new(&self, draft: &std::path::Path, target: &std::path::Path) -> Result<()> {
        let linked = match rename2(draft, target, libc::RENAME_NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(e) if unsupported(&e) => std::fs::hard_link(draft, target),
            Err(e) => Err(e),
        };
        let removed = std::fs::remove_file(draft);
        let path = &self.path;
        match linked {
            Ok(()) => removed.map_err(|e| Fail::Says(format!("{}: {e}", draft.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Fail::Says(format!("{path} already exists: use --force to replace it"))),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP)) => {
                Err(Fail::Says(format!("{path} can’t be written safely on this file system: use --force to write it anyway")))
            }
            Err(e) => Err(Fail::Says(format!("{path}: {e}"))),
        }
    }

    /// The draft over the empty file that was at the path (`document get`
    /// without --force). The two swap places in one step
    /// (RENAME_EXCHANGE), and swap back unless what came out is still an
    /// empty file (`settle_exchange`).
    fn publish_over_empty(&self, draft: &std::path::Path, file: &std::fs::File, written: &[u8], target: &std::path::Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let path = &self.path;
        let ours = file.metadata().ok().map(|m| (m.dev(), m.ino()));
        match rename2(draft, target, libc::RENAME_EXCHANGE) {
            Ok(()) => {}
            // (It went meanwhile: the name is free.)
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.publish_new(draft, target),
            Err(e) => {
                let _ = std::fs::remove_file(draft);
                if unsupported(&e) {
                    return Err(Fail::Says(format!("{path} can’t be replaced safely on this file system: use --force to replace it anyway")));
                }
                return Err(Fail::Says(format!("{path}: {e}")));
            }
        }
        settle_exchange(draft, target, path, ours, written)
    }
}

/// After the draft (`ours`: its device and inode numbers, holding
/// `written`) and what was at `target` swapped places, what came out sits
/// at the draft's name.
/// - Still an empty file: it is removed, and the document stays.
/// - Anything else: the two swap back. op then removes the draft's name
///   only if it holds op's own file with exactly `written` in it. Anything
///   else there is kept and named: a file put at `target` meanwhile, or
///   op's file after a program wrote to it through `target`.
///
/// A check of names can't see everything. A program that already holds
/// the empty file or op's file open can still write through that handle
/// after op has looked. The draft's name can also change again between
/// op's last check and the removal.
fn settle_exchange(draft: &std::path::Path, target: &std::path::Path, path: &str, ours: Option<(u64, u64)>, written: &[u8]) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let out = std::fs::symlink_metadata(draft);
    if out.as_ref().is_ok_and(|m| m.is_file() && m.len() == 0) {
        return std::fs::remove_file(draft).map_err(|e| Fail::Says(format!("{}: {e}", draft.display())));
    }
    let gained = out.is_ok_and(|m| m.is_file());
    let what = if gained { "gained bytes" } else { "changed" };
    let draft_shown = draft.display();
    if let Err(e) = rename2(draft, target, libc::RENAME_EXCHANGE) {
        return Err(Fail::Says(match std::fs::symlink_metadata(draft) {
            Ok(_) => format!("{path} {what} while the document was saved, and couldn’t be put back ({e}): it is at {draft_shown}"),
            Err(_) => format!("{path} {what} while the document was saved, and couldn’t be put back ({e})"),
        }));
    }
    // (O_NONBLOCK, so a pipe put there can't hold op up.)
    let untouched = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(draft).is_ok_and(|file| {
        let mut held = Vec::new();
        file.metadata().is_ok_and(|m| m.is_file() && Some((m.dev(), m.ino())) == ours && m.len() == written.len() as u64)
            && (&file).take(written.len() as u64 + 1).read_to_end(&mut held).is_ok()
            && held == written
    });
    if !untouched {
        return Err(Fail::Says(format!("{path} {what} while the document was saved, so the document isn’t saved over it. What was written to {path} meanwhile is kept at {draft_shown}")));
    }
    let refused = if gained {
        format!("{path} already exists and isn’t empty: the document isn’t saved over it (--force does)")
    } else {
        format!("{path} changed while the document was saved: the document isn’t saved over it (--force does)")
    };
    Err(Fail::Says(match std::fs::remove_file(draft) {
        Ok(()) => refused,
        Err(e) => format!("{refused}. The document’s draft couldn’t be removed ({e}): it is at {draft_shown}"),
    }))
}

/// The person's answer on a terminal to whether `path`, which is there
/// already, may be replaced. Enter (the default), y or yes agree. n, no or
/// the end of input refuse. Any other word asks again.
fn agreed(path: &str) -> Result<bool> {
    let mut answer = String::new();
    loop {
        let mut asking = std::io::stderr();
        write!(asking, "File {path} already exists, overwrite it? [Y/n] ")?;
        asking.flush()?;
        answer.clear();
        if std::io::stdin().read_line(&mut answer)? == 0 {
            writeln!(asking)?;
            return Ok(false);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => {}
        }
    }
}

/// Whether op may use `path` as `mode` says (`W_OK`, and `X_OK` to make a
/// file in a folder), by its effective ids as the write will be: a
/// read-only mount says no too.
fn may_write(path: &std::path::Path, mode: libc::c_int) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated path that outlives the call.
    match unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), mode, libc::AT_EACCESS) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// renameat2(2): `from` to `to`, as `flags` say.
fn rename2(from: &std::path::Path, to: &std::path::Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    match unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Whether renameat2 failed because the file system lacks the flag.
fn unsupported(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP))
}

/// Whether `reference` asks for a file's content (`?attribute=content`), as 1Password's op
/// writes an attachment's: no field is what it names, not even one with the file's name.
fn asks_for_content(reference: &str) -> bool {
    let query = reference.split_once('?').map_or("", |(_, query)| query);
    let attribute = query.split('&').filter_map(|pair| pair.split_once('=')).rfind(|(name, _)| matches!(*name, "attribute" | "attr"));
    attribute.is_some_and(|(_, value)| value.eq_ignore_ascii_case("content"))
}

fn write_read(output: Option<Output>, bytes: &[u8], force: bool) -> Result<ExitCode> {
    match output {
        Some(output) => {
            output.write(bytes)?;
            if !output.is_stdout() {
                put(format!("{}\n", output.path))?;
            }
        }
        None => {
            if std::io::stdout().is_terminal() && !force && std::str::from_utf8(bytes).is_err() {
                return Err(Fail::Says("The file isn’t text: save it with --out-file FILE, or print it anyway with --force".into()));
            }
            put(bytes)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn read(a: &Args, reference: &str) -> Result<ExitCode> {
    let reference = text::reference(reference, &environment().text)?;
    let output = Output::claim(a, Unforced::Asked)?;
    // (Not a field's: an attachment's, its bytes as they are, as
    // 1Password's op reads a file.)
    let local_first = desktop::local_first(a);
    let from_host = std::env::var_os("OLO_REX_REMOTE_HOST").is_some();
    let field = if !local_first && asks_for_content(&reference) {
        if from_host {
            check_reference(&reference)?;
        }
        None
    } else if local_first || from_host {
        let mut answers = local_values(std::slice::from_ref(&reference), true)?;
        match answers.pop().unwrap() {
            Lookup::Field(text) => Some(Ok(vec![text])),
            Lookup::Attachment => None,
            Lookup::Missing if !local_first => return Err("op: the reference wasn't found on the desktop".into()),
            Lookup::Missing => {
                let bytes = desktop::read(&reference, output.is_some() || a.enabled("no-newline"))?;
                return write_read(output, &bytes, a.enabled("force"));
            }
        }
    } else {
        Some(resolve(a, vec![reference.clone()]))
    };
    let value = match field {
        Some(Ok(mut values)) => values.pop().unwrap_or_default(),
        not_a_field => {
            let file = match (ask(CliQuery::FileGet { reference }), not_a_field) {
                (Ok(file), _) => file,
                (Err(_), Some(Err(not_a_field))) => return Err(not_a_field),
                (Err(why), _) => return Err(why),
            };
            let bytes = file_bytes(&file)?;
            return write_read(output, &bytes, a.enabled("force"));
        }
    };
    let newline = if a.enabled("no-newline") { "" } else { "\n" };
    match output {
        Some(output) => {
            output.write(value.as_bytes())?;
            if !output.is_stdout() {
                put(format!("{}\n", output.path))?;
            }
        }
        None => put(format!("{value}{newline}"))?,
    }
    Ok(ExitCode::SUCCESS)
}

fn inject(a: &Args) -> Result<ExitCode> {
    // Olo's op doesn't yet check each value as 1Password's --strict does,
    // so it refuses the flag before it reads, asks or writes anything.
    if a.enabled("strict") {
        return Err(Fail::Says("op inject: --strict is not supported yet.".into()));
    }
    let source = match a.get(&["in-file", "i"]).filter(|path| !path.is_empty()) {
        Some(path) => std::fs::read_to_string(host_file(path)?).map_err(|e| format!("{path}: {e}"))?,
        None if a.has(&["in-file", "i"]) => return Err(Fail::Says("--in-file needs a file name".into())),
        None => {
            let mut t = String::new();
            std::io::stdin().read_to_string(&mut t)?;
            t
        }
    };
    let template = text::Template::parse(&source);
    let references = template.references(&environment().text)?;
    let output = Output::claim(a, Unforced::Asked)?;
    let values = resolve(a, references)?;
    let out = template.fill(&mut values.iter());
    match output {
        Some(output) => {
            output.write(out.as_bytes())?;
            if !output.is_stdout() {
                put(format!("{}\n", output.path))?;
            }
        }
        None => put(out)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// `op run`: the command, with the secrets its environment refers to put
/// in. A variable of ours whose value starts with `op://` gets its
/// secret. An `--env-file`'s value is read whole where all of it can be
/// one reference (so names with spaces work), and as a template
/// otherwise. The secrets are masked in the command's output unless
/// `--no-masking`.
fn op_run(a: &Args) -> Result<ExitCode> {
    let Some((program, args)) = a.rest.split_first() else {
        return Err(Fail::Says("op run needs a command: op run -- command [args]".into()));
    };
    let Environment { text: mut vars, other } = environment();
    let mut from_files: Vec<String> = Vec::new();
    for path in a.all(&["env-file"]) {
        let text = std::fs::read_to_string(host_file(path)?).map_err(|e| format!("{path}: {e}"))?;
        for (k, v) in text::env_file(&text, &vars).map_err(|(key, e)| e.message(&format!("{path}: {key}")))? {
            vars.retain(|(x, _)| *x != k);
            if !from_files.contains(&k) {
                from_files.push(k.clone());
            }
            vars.push((k, v));
        }
    }
    // Every reference is read before Passwords is asked, and its values
    // are put in after, never read again.
    let mut references = Vec::new();
    let mut fills = Vec::new();
    for (i, (key, value)) in vars.iter().enumerate() {
        let from_file = from_files.contains(key);
        let whole = if from_file { text::is_one_reference(value) } else { value.starts_with("op://") };
        if whole {
            references.push(text::reference(value, &vars)?);
            fills.push((i, None));
        } else if from_file {
            let template = text::Template::parse(value);
            references.extend(template.references(&vars)?);
            fills.push((i, Some(template)));
        }
    }
    let values = resolve(a, references)?;
    let mut next = values.iter();
    let filled: Vec<(usize, String)> = fills
        .into_iter()
        .map(|(i, template)| match template {
            Some(template) => (i, template.fill(&mut next)),
            None => (i, next.next().cloned().unwrap_or_default()),
        })
        .collect();
    for (i, value) in filled {
        vars[i].1 = value;
    }
    let mask = !a.enabled("no-masking") && !values.is_empty();
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).env_clear().envs(other).envs(vars);
    if mask {
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    // Ctrl+C is the command's to act on; we stay to pass on its last words.
    // SAFETY: setting a signal's disposition to ignore.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let mut pumps = Vec::new();
    if mask {
        let out = child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>);
        let err = child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>);
        for (from, to_err) in [(out, false), (err, true)] {
            let Some(from) = from else { continue };
            let secrets = values.clone();
            // (A failed write ends the pump, and its end of the command's
            // pipe closes with it. The command then meets a closed output,
            // as it would writing there itself, instead of running on with
            // nobody reading.)
            let pump = std::thread::spawn(move || mask_output(from, &secrets, |b| if to_err { std::io::stderr().write_all(b).map_err(|e| unwritten(e, "/dev/stderr")) } else { put(b) }));
            pumps.push(pump);
        }
    }
    let status = child.wait()?;
    let mut passed = Ok(());
    for pump in pumps {
        let result = pump.join().unwrap_or_else(|_| Err(Fail::Says("op run couldn’t finish masking the command’s output".into())));
        passed = passed.and(result);
    }
    use std::os::unix::process::ExitStatusExt;
    // (A command that succeeded, or died of the SIGPIPE that closing its
    // pipe caused, ends as op's own write did: a full disk is an [ERROR]
    // and 1, a reader gone a quiet 141. A command that failed on its own
    // keeps its status, and a full disk is still said.)
    if let Err(failed) = passed {
        if status.success() || status.signal() == Some(libc::SIGPIPE) {
            return Err(failed);
        }
        if let Fail::Says(message) = failed {
            say_error(&message);
        }
    }
    Ok(match (status.code(), status.signal()) {
        (Some(c), _) => ExitCode::from(c as u8),
        (None, Some(sig)) => ExitCode::from((128 + sig) as u8),
        _ => ExitCode::from(1),
    })
}

fn mask_output(mut from: impl Read, secrets: &[String], mut pass: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut masker = text::Masker::new(secrets);
    let mut buf = vec![0u8; 16 << 10];
    loop {
        match from.read(&mut buf) {
            // Only EOF proves the held bytes can't be the start of a secret.
            Ok(0) => return pass(&masker.finish()),
            Ok(n) => pass(&masker.push(&buf[..n]))?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Fail::Says(format!("op run couldn’t read the command’s output: {e}"))),
        }
    }
}

const HELP: &str = "\
op: 1Password's command-line tool, answered by Olo's Passwords.

Usage:  op [command] [flags]

Commands:
  read REFERENCE          Print the secret an op:// reference names
                          (-n: no newline, -o FILE: write it to FILE)
  inject [-i IN] [-o OUT] Fill a template's references: {{ op://... }}, and
                          bare op://... ones too, comments included
                          (--file-mode MODE: the file's mode, 0600 unless given)
  run [--env-file F] -- COMMAND
                          Run COMMAND with op:// values in its environment
                          filled in (masked in its output; --no-masking)
  item list               List items (--vault, --categories, --tags, --include-archive)
  item get ITEM           Show an item (--vault, --fields, --reveal, --otp, --include-archive)
  item create [-] [ASSIGNMENT...]
                          Make an item (--category, --title, --vault, --url,
                          --tags, --generate-password[=RECIPE], --template F,
                          - for a template on standard input, --dry-run)
  item edit ITEM [ASSIGNMENT...]
                          Change an item (the same flags; --include-archive; field[delete])
  item delete ITEM|-      Delete an item (--archive: to the Archive; --include-archive)
  item unarchive ITEM     Restore an archived item to Active (--vault)
  item move ITEM --destination-vault VAULT
                          Move an item to another vault (--include-archive)
  item template list | get CATEGORY
                          The categories, or one's template (-o FILE)
  document get ITEM       Print a document's file (-o FILE to save it)
  document list | delete ITEM
                          List documents, or delete one

An assignment is [section.]field[[type]]=value: password (the default
for a new field), text, email, url, date, monthYear, phone or otp; or
field[delete] to take a field away. A change asks first in Passwords.
  vault list | get VAULT  List vaults, or show one
  whoami                  Show the account in use
  account list            List the accounts
  signin                  Allow this terminal session (Passwords asks)

Global flags:
  --format human|json     How to print (or OP_FORMAT)
  --account ACCOUNT       The account (or OP_ACCOUNT)

Olo's op does not support --config, --encoding, or --session.

The first time a terminal session reaches for a secret, Passwords asks
whether to allow it. Turn op off in Preferences > Security.
";

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_masked_stream_survives_interruption_and_reports_lost_output() {
        struct InterruptedOnce(bool);
        impl Read for InterruptedOnce {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                if std::mem::take(&mut self.0) { Err(std::io::ErrorKind::Interrupted.into()) } else { Ok(0) }
            }
        }

        // The interruption splits a secret. The failed read leaves the next one incomplete.
        let dir = crate::test_dir::new("op-read-");
        let input = b"value: cod".as_slice().chain(InterruptedOnce(true)).chain(b"eword\ncod".as_slice()).chain(std::fs::File::open(dir.path()).unwrap());
        let mut out = Vec::new();
        let result = mask_output(input, &["codeword".into()], |bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        });
        assert_eq!(out, format!("value: {}\n", text::CONCEALED).as_bytes());
        assert!(matches!(result, Err(Fail::Says(_))));
    }

    fn args(line: &[&str]) -> Args {
        Args::parse(line.iter().map(|x| x.to_string()).collect()).ok().expect("valid arguments")
    }

    #[test]
    fn switches_take_booleans_and_leave_the_next_word_alone() {
        for name in SWITCHES {
            let flag = format!("--{name}");
            let off = format!("{flag}=false");
            assert!(args(&[&flag]).enabled(name));
            let a = args(&[&flag, &off, "field=value"]);
            assert_eq!(a.switches.get(*name), Some(&false), "{name}");
            assert_eq!(a.words, ["field=value"]);
            assert!(args(&[&off, &format!("{flag}=true")]).enabled(name));
            for value in ["", "maybe"] {
                assert!(Args::parse(vec![format!("{flag}={value}"), off.clone()]).is_err(), "{name}");
            }
        }
        for (short, name) in [("-h", "help"), ("-v", "version"), ("-n", "no-newline"), ("-f", "force")] {
            assert!(!args(&[short, &format!("--{name}=false")]).enabled(name));
            assert!(!args(&[&format!("--{name}"), &format!("{short}=false")]).enabled(name));
            assert!(args(&[&format!("--{name}=false"), short]).enabled(name));
        }
        let a = args(&["--out-file=false", "--ssh-generate-key=ed25519", "label=text"]);
        assert_eq!(a.get(&["out-file"]), Some("false"));
        assert_eq!(a.get(&["ssh-generate-key"]), Some("ed25519"));
        assert_eq!(a.words, ["label=text"]);
    }

    /// `op item create` as 1Password's docs write it: the switches that
    /// take a value only after `=` leave the next word an assignment.
    #[test]
    fn an_item_create_reads_as_1passwords() {
        let a = args(&[
            "item",
            "create",
            "--category=login",
            "--title",
            "HBO Max",
            "--vault",
            "Tutorial",
            "--url",
            "https://www.hbomax.com",
            "--generate-password",
            "username=john.doe@acme.org",
            "--tags",
            "tutorial,entertainment",
            "Subscription Info.Renewal Date[date]=2022-12-31",
            "--dry-run",
        ]);
        let words: Vec<&str> = a.words.iter().map(String::as_str).collect();
        assert_eq!(words, ["item", "create", "username=john.doe@acme.org", "Subscription Info.Renewal Date[date]=2022-12-31"]);
        let c = change(&a, &words[2..], None).ok().unwrap();
        assert_eq!((c.category.as_deref(), c.title.as_deref(), c.url.as_deref()), (Some("login"), Some("HBO Max"), Some("https://www.hbomax.com")));
        assert_eq!(c.generate_password.as_deref(), Some(""));
        assert_eq!(c.tags, Some(vec!["tutorial".to_string(), "entertainment".to_string()]));
        assert_eq!(c.assignments.len(), 2);
        assert_eq!(c.assignments[1].section.as_deref(), Some("Subscription Info"));
        assert!(a.enabled("dry-run") && a.get(&["vault"]) == Some("Tutorial"));
        // A recipe after `=`; tags emptied; a favourite said false.
        let a = args(&["item", "edit", "x", "--generate-password=letters,digits,symbols,32", "--tags=", "--favorite=false"]);
        let c = change(&a, &[], None).ok().unwrap();
        assert_eq!((c.generate_password.as_deref(), c.tags, c.favorite), (Some("letters,digits,symbols,32"), Some(vec![]), Some(false)));
        // An assignment that isn't one is said so, not sent.
        assert!(change(&args(&[]), &["=x"], None).is_err());
    }

    /// A host's `op` (Rex's bridge says so) runs no command here and
    /// reads or writes no file but those in the bridge's folder for it.
    #[test]
    fn a_hosts_op_stays_in_its_folder() {
        // SAFETY: this test alone sets these, and puts them back.
        unsafe {
            std::env::set_var("OLO_REX_REMOTE_HOST", "build");
            std::env::set_var("OLO_REX_OP_DIR", "/run/user/1/olo-rex-op-x");
        }
        assert!(run(vec!["run".into(), "--".into(), "id".into()]).is_err());
        assert!(host_file("/etc/passwd").is_err() && host_file("relative.json").is_err());
        assert!(host_file("/run/user/1/olo-rex-op-x/../../../etc/passwd").is_err());
        assert!(host_file("/run/user/1/olo-rex-op-x/in-3").is_ok());
        unsafe {
            std::env::remove_var("OLO_REX_REMOTE_HOST");
            std::env::remove_var("OLO_REX_OP_DIR");
        }
        assert!(host_file("relative.json").is_ok());
    }

    /// Items named on standard input: JSON with ids (one, a list, one
    /// after another), else a line each.
    #[test]
    fn items_named_on_standard_input() {
        assert_eq!(items_named(r#"[{"id":"a1","title":"A"},{"id":"b2"}]"#), ["a1", "b2"]);
        assert_eq!(items_named("{\"id\":\"a1\"}\n{\"id\":\"b2\"}\n"), ["a1", "b2"]);
        assert_eq!(items_named("Defunct Login\n\nOld Key\n"), ["Defunct Login", "Old Key"]);
    }

    #[test]
    fn arguments() {
        let a = args(&["item", "get", "My Item", "--vault=Dev", "--fields", "label=password,username", "--reveal", "--format", "json", "-o", "x"]);
        assert_eq!(a.words, ["item", "get", "My Item"]);
        assert_eq!(a.get(&["vault"]), Some("Dev"));
        assert_eq!(a.get(&["fields"]), Some("label=password,username"));
        assert!(a.enabled("reveal"));
        assert!(a.json());
        assert_eq!(a.get(&["out-file", "o"]), Some("x"));
        let r = args(&["run", "--env-file", ".env", "--", "printenv", "--", "X"]);
        assert_eq!(r.words, ["run"]);
        assert_eq!(r.all(&["env-file"]), [".env"]);
        assert_eq!(r.rest, ["printenv", "--", "X"]);
    }

    #[test]
    fn fields() {
        let item = serde_json::json!({ "fields": [
            { "id": "username", "label": "username", "type": "STRING", "value": "me" },
            { "id": "password", "label": "password", "type": "CONCEALED", "value": "pw" },
            { "id": "x", "label": "API Key", "type": "CONCEALED", "value": "k" },
        ]});
        let got: Vec<String> = chosen(&item, "label=password,username").iter().map(|f| s(f, "value")).collect();
        assert_eq!(got, ["pw", "me"]);
        let got: Vec<String> = chosen(&item, "type=concealed").iter().map(|f| s(f, "value")).collect();
        assert_eq!(got, ["pw", "k"]);
        assert_eq!(chosen(&item, "api key").len(), 1);
    }

    #[test]
    fn include_archive_flag_parsing() {
        let a = args(&["item", "get", "--include-archive", "Archived Login"]);
        assert_eq!(a.words, ["item", "get", "Archived Login"]);
        assert!(include_archive(&a));
        let off = args(&["item", "list", "--include-archive=false"]);
        assert!(!include_archive(&off));
        let default = args(&["item", "list"]);
        assert!(!default.switches.contains_key("include-archive"));
    }

    /// Whether the folder's file system swaps two names in one step
    /// (RENAME_EXCHANGE).
    fn exchanges(dir: &std::path::Path) -> bool {
        let (a, b) = (dir.join("probe-a"), dir.join("probe-b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let swapped = match rename2(&a, &b, libc::RENAME_EXCHANGE) {
            Ok(()) => true,
            Err(e) if unsupported(&e) => false,
            Err(e) => panic!("RENAME_EXCHANGE: {e}"),
        };
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&b).unwrap();
        swapped
    }

    /// What `settle_exchange` finds after `document get` swapped its draft
    /// in for an empty file that gained bytes ("theirs"), when the path
    /// changed again before op could swap back. The window is inside one
    /// call, so the state after the exchange is set up here by hand: op's
    /// document at the path, untouched, rewritten in place, replaced by a
    /// third file, or gone. op removes only its own untouched draft. Every
    /// other file stays whole, and the error says where it is. (Where the
    /// file system can't swap, op refuses before any swap, and the swap
    /// back here fails with each file left where it was.)
    #[test]
    fn an_undone_exchange_keeps_every_file_and_says_where() {
        use std::os::unix::fs::MetadataExt;
        let dir = crate::test_dir::new("op-settle-");
        let exchanges = exchanges(dir.path());
        let (draft, target) = (dir.path().join(".op-1-0"), dir.path().join("doc.txt"));
        let read = |path: &std::path::Path| std::fs::read_to_string(path).ok();
        // "theirs" at the draft's name, and op's document at the path.
        let swapped = || {
            let _ = std::fs::remove_file(&draft);
            let _ = std::fs::remove_file(&target);
            std::fs::write(&draft, "theirs").unwrap();
            std::fs::write(&target, "document").unwrap();
            std::fs::metadata(&target).map(|m| (m.dev(), m.ino())).ok()
        };
        let settle = |ours, written: &[u8]| match settle_exchange(&draft, &target, "doc.txt", ours, written) {
            Err(Fail::Says(message)) => message,
            Err(Fail::Closed) => panic!("closed"),
            Ok(()) => panic!("settled"),
        };
        let not_back = |message: &str, what: &str, case: &str| {
            assert!(message.starts_with(&format!("doc.txt {what} while the document was saved, and couldn’t be put back (")), "{case}: {message}");
            assert!(message.ends_with(&format!("): it is at {}", draft.display())), "{case}: {message}");
        };
        let kept = format!("doc.txt gained bytes while the document was saved, so the document isn’t saved over it. What was written to doc.txt meanwhile is kept at {}", draft.display());

        // Untouched: "theirs" goes back, and op's draft goes.
        let ours = swapped();
        let message = settle(ours, b"document");
        if exchanges {
            assert_eq!(message, "doc.txt already exists and isn’t empty: the document isn’t saved over it (--force does)", "untouched");
            assert_eq!((read(&target).as_deref(), draft.exists()), (Some("theirs"), false), "untouched");
        } else {
            not_back(&message, "gained bytes", "untouched");
            assert_eq!((read(&target).as_deref(), read(&draft).as_deref()), (Some("document"), Some("theirs")), "untouched");
        }

        // Rewritten in place through the path, to as many bytes.
        let ours = swapped();
        std::fs::write(&target, "12345678").unwrap();
        let message = settle(ours, b"document");
        if exchanges {
            assert_eq!(message, kept, "rewritten in place");
            assert_eq!((read(&target).as_deref(), read(&draft).as_deref()), (Some("theirs"), Some("12345678")), "rewritten in place");
        } else {
            not_back(&message, "gained bytes", "rewritten in place");
            assert_eq!((read(&target).as_deref(), read(&draft).as_deref()), (Some("12345678"), Some("theirs")), "rewritten in place");
        }

        // A third file put at the path.
        let ours = swapped();
        std::fs::write(dir.path().join("third"), "third").unwrap();
        std::fs::rename(dir.path().join("third"), &target).unwrap();
        let message = settle(ours, b"document");
        if exchanges {
            assert_eq!(message, kept, "a third file");
            assert_eq!((read(&target).as_deref(), read(&draft).as_deref()), (Some("theirs"), Some("third")), "a third file");
        } else {
            not_back(&message, "gained bytes", "a third file");
            assert_eq!((read(&target).as_deref(), read(&draft).as_deref()), (Some("third"), Some("theirs")), "a third file");
        }

        // Nothing at the path, and a folder where the empty file was.
        swapped();
        std::fs::remove_file(&draft).unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&draft).unwrap();
        std::fs::write(draft.join("kept"), "theirs").unwrap();
        not_back(&settle(None, b"document"), "changed", "the path gone");
        assert_eq!(read(&draft.join("kept")).as_deref(), Some("theirs"), "the path gone");
    }
}
