//! An item's attachments through `oa`: read out of the Vault into a file (`oa vault get
//! --file`) and brought in with their item (`oa vault import`), against a daemon of the
//! test's own.

use std::io::{BufRead as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc::Receiver;

use olo_armada_proto::{Request, ResponseData, RpcEnvelope, RpcReply, VaultFileContent, VaultFileData, VaultFileSummary};

#[path = "../src/test_dir.rs"]
mod test_dir;

/// A folder with the homes `oa` looks in.
fn place(name: &str) -> test_dir::TestDir {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = test_dir::TestDir::new(name);
    for d in ["home", "state", "rt", "saved"] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d)).unwrap();
    }
    dir
}

/// `oa ARGS` in `dir`'s homes, asking the daemon at its `d.sock`, `before` a shell's words
/// ahead of it.
fn oa(dir: &Path, before: &str, args: &[&str]) -> Output {
    Command::new("/bin/sh")
        .args(["-c", &format!("{before} exec \"$0\" \"$@\""), env!("CARGO_BIN_EXE_oa")])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
        .env("OLO_ARMADA_SOCK", dir.join("d.sock"))
        .env("OLO_ARMADA_OP_BIN", dir.join("op"))
        .env("XDG_RUNTIME_DIR", dir.join("rt"))
        .output()
        .unwrap()
}

/// The daemon at `dir`'s `d.sock`: `answer`'s data, or its refusal's words; and what it is
/// asked.
fn daemon(dir: &Path, answer: impl Fn(&Request) -> Result<ResponseData, String> + Send + 'static) -> Receiver<Request> {
    let listener = UnixListener::bind(dir.join("d.sock")).unwrap();
    let (tx, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = std::io::BufReader::new(&stream).read_line(&mut line);
            let Ok(env) = serde_json::from_str::<RpcEnvelope>(&line) else { continue };
            let reply = match answer(&env.request) {
                Ok(data) => RpcReply::ok(env.id, data),
                Err(words) => RpcReply::err(env.id, "refused", words),
            };
            let _ = tx.send(env.request);
            let _ = stream.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes());
        }
    });
    asked
}

/// A `vault get` that isn't one of its four forms is refused before the daemon is asked:
/// an option it doesn't know, one with no value or given twice, two forms at once, and a
/// word too many. (Faults: each of these but the last four read the whole item and printed
/// every secret of it, `--out export.bin` too; `--out ''`, a script's variable that held
/// nothing, sent the attachment to standard output.)
#[test]
fn a_vault_get_that_is_none_of_its_forms_reads_nothing() {
    let dir = place("vault-options");
    let asked = daemon(&dir, |request| match request {
        Request::VaultRead { item_id, .. } => Ok(ResponseData::VaultItemDetail(
            serde_json::from_value(serde_json::json!({
                "item": { "item_id": item_id, "tree_id": "t", "title": "Deploy", "category": "LOGIN", "created_by": "dana", "created_at": 0, "updated_at": 0 },
                "fields": [{ "key": "password", "label": "password", "value": "correct-horse", "secret": true }]
            }))
            .unwrap(),
        )),
        _ => Err("not in this test".into()),
    });
    let cases: &[&[&str]] = &[
        &["--out", "export.bin"],
        &["--out=export.bin"],
        &["--fil", "a", "--out", "export.bin"],
        &["--feild", "password"],
        &["--json", "--feild=password"],
        &["password"],
        &["--outline", "--field", "password"],
        &["--outline", "--out", "x"],
        &["--field", "password", "--file", "a"],
        &["--field", "password", "--out", "x"],
        &["--field", "password", "--field", "pin"],
        &["--field="],
        &["--screen"],
        &["--file="],
        &["--file"],
        &["--file", ""],
        &["--file", "a", "--out"],
        &["--file", "a", "--out", ""],
        &["--file", "a", "--file", "b"],
        &["--file", "a", "--out", "x", "--out", "y"],
        &["--field"],
        &["--field", ""],
        &["--field", "", "--json"],
    ];
    for given in cases {
        let args = [&["vault", "get", "t", "vi-1"][..], *given].concat();
        let out = oa(&dir, "", &args);
        assert_eq!(out.status.code(), Some(2), "oa {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "oa {args:?} doesn't say what is wrong");
        assert_eq!(asked.try_iter().count(), 0, "oa {args:?} asked the daemon");
    }
    // The forms themselves, an option's value after it or after `=`.
    let forms: [(&[&str], Option<&str>); 4] =
        [(&[], None), (&["--field", "password"], Some("password")), (&["--field=password"], Some("password")), (&["--json", "--field", "password"], Some("password"))];
    for (given, field) in forms {
        let args = [&["vault", "get", "t", "vi-1"][..], given].concat();
        let out = oa(&dir, "", &args);
        assert!(out.status.success(), "oa {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let asked: Vec<_> = asked.try_iter().collect();
        assert!(matches!(asked.as_slice(), [Request::VaultRead { field: f, .. }] if f.as_deref() == field), "oa {args:?} asked {} things", asked.len());
    }
}

/// The option a reference gives for a field, run by a shell, asks for that field, whatever
/// its key holds. (Faults: a field named `--region` or `--json` was taken for an option of
/// `oa`'s, and refused or left out; one whose key has a line break gave a reference of two
/// lines, the second a command of its own.) A key no command can be given, blank or with a
/// NUL in it, gets the option that lists the item's fields. (Fault: `oa` refused the one as
/// no value, and was given the other up to its NUL, which is another field's key.)
#[test]
fn the_option_for_a_field_asks_for_that_field_whatever_its_key() {
    let dir = place("vault-keys");
    let asked = daemon(&dir, |_| Err("not in this test".into()));
    let run = |option: &str| {
        let out = Command::new("bash")
            .args(["-c", &format!("oa() {{ \"$OA\" \"$@\"; }}; oa vault get t vi-1 {option}")])
            .current_dir(&*dir)
            .env_clear()
            .env("OA", env!("CARGO_BIN_EXE_oa"))
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.join("home"))
            .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
            .env("OLO_ARMADA_SOCK", dir.join("d.sock"))
            .env("XDG_RUNTIME_DIR", dir.join("rt"))
            .output()
            .unwrap();
        (asked.try_iter().collect::<Vec<_>>(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let mut wrong = Vec::new();
    for key in ["", " ", "\t", "\n\n", "\u{2003}\u{2028}", "password\0", "pass\0word", "\0"] {
        let option = olo_armada_proto::vault_field_option(key);
        let (asked, said) = run(&option);
        if !matches!(asked.as_slice(), [Request::VaultOutline { .. }]) {
            wrong.push(format!("{key:?}, given as {option}, asked for {asked:?}: {said}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    for key in ["password", "--region", "--json", "--field=x", "-h", "--help", "api key$(touch ran)", "it's", "a\nb; touch ran", "tab\there\u{1b}[2J", "Schlüssel\u{2028}2\n", "back\\slash\n'"] {
        let option = olo_armada_proto::vault_field_option(key);
        assert!(!option.chars().any(|c| c.is_control() || c == '\u{2028}'), "{key:?} isn't given on one line: {option:?}");
        let (asked, said) = run(&option);
        assert!(matches!(asked.as_slice(), [Request::VaultRead { field: Some(field), .. }] if field == key), "{key:?}, given as {option}, asked for {asked:?}: {said}");
    }
    assert!(!dir.join("ran").exists(), "a key ran a command of its own");
}

/// An attachment is saved whole, for its owner alone, or not at all: a part given twice and
/// a disk that is full leave nothing where it was to go, and the same command works once
/// there is room. (Faults: the first part taken for the second made a file of the right
/// size and the wrong bytes; and half an attachment stayed under its name, which the next
/// try refused to replace.)
#[test]
fn an_attachment_is_saved_whole_or_not_at_all() {
    let dir = place("vault-save");
    let content: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
    let sent = content.clone();
    let _asked = daemon(&dir, move |request| {
        let Request::VaultReadFile { item_id, offset, .. } = request else { return Err("not in this test".into()) };
        let offset = if item_id == "again" { 0 } else { *offset };
        let at = offset as usize;
        let file = VaultFileSummary { id: "vf-1".into(), name: "a.key".into(), size: sent.len() as u64, section: None };
        Ok(ResponseData::VaultFile(VaultFileContent { item_id: item_id.clone(), file, offset, data: VaultFileData::encode(&sent[at..(at + 2500).min(sent.len())]) }))
    });
    let saved = dir.join("saved");
    let to = saved.join("a.key");
    let get = |before: &str, item: &str| oa(&dir, before, &["vault", "get", "t", item, "--file", "a.key", "--out", to.to_str().unwrap()]);
    let left = || std::fs::read_dir(&saved).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>();

    // (A limit on a file's size that the attachment is over, the signal that would end `oa`
    // ignored: the write past it fails, as on a full disk.)
    for (what, before, item) in [("a part given twice", "", "again"), ("no room", "trap '' XFSZ; ulimit -f 2;", "vi-1")] {
        let out = get(before, item);
        assert_eq!((out.status.code(), left()), (Some(1), Vec::new()), "{what}: {}", String::from_utf8_lossy(&out.stderr));
    }
    let out = get("", "vi-1");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::fs::read(&to).unwrap() == content, "what was saved isn't what the daemon sent");
    assert_eq!((std::fs::metadata(&to).unwrap().permissions().mode() & 0o777, left().len()), (0o600, 1));
}

/// `oa vault import --json` prints the daemon's whole reply, as every other command does,
/// and an answer that isn't the item added is a failure. (Faults: the item alone was
/// printed, so a script that asked for `ok` found nothing; and an answer with no item in it
/// ended as a success that said nothing.)
#[test]
fn an_import_prints_the_reply_and_fails_without_the_item() {
    let dir = place("vault-import-json");
    std::fs::write(dir.join("op"), "#!/bin/sh\necho '{\"id\":\"i1\",\"title\":\"Deploy\",\"vault\":{\"id\":\"v1\",\"name\":\"Work\"},\"category\":\"LOGIN\",\"fields\":[],\"files\":[]}'\n").unwrap();
    std::fs::set_permissions(dir.join("op"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let _asked = daemon(&dir, |request| match request {
        Request::VaultImportWhole { item, .. } if item.tree_id == "empty" => Ok(ResponseData::Ok),
        Request::VaultImportWhole { item, .. } if item.tree_id == "t" => Ok(ResponseData::VaultItem(
            serde_json::from_value(serde_json::json!({ "item_id": "vi-1", "tree_id": "t", "title": item.title, "category": "LOGIN", "created_by": "dana", "created_at": 0, "updated_at": 0 })).unwrap(),
        )),
        _ => Err("The Vault is full.".into()),
    });
    for (tree, code, error) in [("t", 0, None), ("empty", 1, Some("invalid_reply")), ("full", 1, Some("refused"))] {
        let out = oa(&dir, "", &["vault", "import", tree, "op://Work/Deploy", "--json"]);
        let said: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        assert_eq!((out.status.code(), said["ok"].as_bool(), said["error_code"].as_str()), (Some(code), Some(code == 0), error), "{tree}: {}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(serde_json::from_value::<RpcReply>(said).ok().and_then(|r| r.data).is_some(), code == 0, "{tree}: the item");
        let plain = oa(&dir, "", &["vault", "import", tree, "op://Work/Deploy"]);
        assert_eq!((plain.status.code(), plain.stderr.is_empty()), (Some(code), code == 0), "{tree}, without --json");
    }
}

/// An import the daemon refuses lets go of the attachments sent for it. (Fault: the daemon
/// held them for minutes, and had no room for the next item's.)
#[test]
fn a_refused_import_lets_go_of_its_attachments() {
    let dir = place("vault-import");
    std::fs::write(
        dir.join("op"),
        r#"#!/bin/sh
case "$1" in
  item) echo '{"id":"i1","title":"Deploy","vault":{"id":"v1","name":"Work"},"category":"LOGIN","fields":[],"files":[{"id":"f1","name":"a.key","size":3}]}' ;;
  read) printf abc ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(dir.join("op"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let asked = daemon(&dir, |request| match request {
        Request::VaultFilePart { .. } | Request::VaultUploadsDrop { .. } => Ok(ResponseData::Ok),
        _ => Err("Only people can import from a password store.".into()),
    });
    let out = oa(&dir, "", &["vault", "import", "t", "op://Work/Deploy"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let asked: Vec<Request> = asked.try_iter().collect();
    let [Request::VaultFilePart { upload, .. }, Request::VaultImportWhole { .. }, Request::VaultUploadsDrop { uploads }] = asked.as_slice() else { panic!("{asked:?}") };
    assert_eq!(uploads, std::slice::from_ref(upload));
}
