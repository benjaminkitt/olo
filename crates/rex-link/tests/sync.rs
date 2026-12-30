//! The helper's side of a session keeping files in step (`olo-rex-link
//! sync`), spoken to over its input and output as the app speaks to it
//! over SSH: a folder sent to it and taken from it, its options, and the
//! index it keeps so a second session costs next to nothing.
#[path = "support/scratch.rs"]
mod scratch;

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use olo_rex_sync::wire::{FolderSource, Options, receive, send};

struct Pipes {
    to: ChildStdin,
    from: ChildStdout,
}

impl Read for Pipes {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.from.read(buf)
    }
}

impl Write for Pipes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.to.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

fn folders<const N: usize>(names: [&str; N]) -> (tempfile::TempDir, [PathBuf; N]) {
    let (fixture, root) = scratch::new("sync");
    let folders = names.map(|name| {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        path
    });
    (fixture, folders)
}

fn helper(args: &[&str], cache: &Path) -> (Child, Pipes) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).arg("sync").args(args).env("XDG_CACHE_HOME", cache).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let pipes = Pipes { to: child.stdin.take().unwrap(), from: child.stdout.take().unwrap() };
    (child, pipes)
}

fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn a_folder_goes_to_the_helper_and_comes_from_it() {
    let (_fixture, [src, dst, back, cache]) = folders(["src", "dst", "back", "cache"]);
    fs::create_dir_all(src.join("dist/bin")).unwrap();
    fs::write(src.join("dist/bin/tool"), vec![7u8; 300_000]).unwrap();
    fs::write(src.join("dist/notes.txt"), b"built\n".repeat(1000)).unwrap();
    fs::write(src.join("skip.tmp"), b"not this").unwrap();

    // To the helper, receiving, `--exclude` passed on.
    let (mut child, pipes) = helper(&["receive", dst.to_str().unwrap(), "--exclude", "*.tmp"], &cache);
    let sent = send(pipes, &FolderSource::new(&src), Options { filter: olo_rex_sync::index::Filter { exclude: vec!["*.tmp".into()], ..Default::default() }, ..Default::default() }).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(sent.new, 2, "{sent:?}");
    assert!(sent.errors.is_empty(), "{:?}", sent.errors);
    let mut want = tree(&src);
    want.retain(|(p, _)| p != "skip.tmp");
    assert_eq!(tree(&dst), want);

    // Again, nothing changed: the helper kept its index (in the cache
    // folder it was given), so a few dozen bytes.
    assert!(fs::read_dir(cache.join("olo/rex-sync")).unwrap().count() == 1);
    let (mut child, pipes) = helper(&["receive", dst.to_str().unwrap(), "--exclude", "*.tmp"], &cache);
    let again = send(pipes, &FolderSource::new(&src), Options { filter: olo_rex_sync::index::Filter { exclude: vec!["*.tmp".into()], ..Default::default() }, ..Default::default() }).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(again.wire_bytes() < 256, "{} bytes", again.wire_bytes());

    // From the helper, sending: the same tree here.
    let (mut child, pipes) = helper(&["send", dst.to_str().unwrap()], &cache);
    let got = receive(pipes, &back, Options::default()).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(got.errors.is_empty(), "{:?}", got.errors);
    assert_eq!(tree(&back), want);

    // `--delete` and `--keep-newer` are the receiver's: passed on to it.
    fs::write(dst.join("extra"), b"only there").unwrap();
    let (mut child, pipes) = helper(&["receive", dst.to_str().unwrap(), "--delete", "--no-cache", "--exclude", "*.tmp"], &cache);
    let mirrored = send(pipes, &FolderSource::new(&src), Options { filter: olo_rex_sync::index::Filter { exclude: vec!["*.tmp".into()], ..Default::default() }, ..Default::default() }).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(mirrored.removed, 1, "{mirrored:?}");
    assert!(!dst.join("extra").exists());

}

/// A folder named by a relative path is under the home (`$HOME`), not
/// where the helper runs: over SSH that is the account's home as the
/// system keeps it, which isn't always `$HOME` (the rig's far host).
#[test]
fn a_relative_folder_is_under_the_home() {
    let (_fixture, [src, home, elsewhere, cache]) = folders(["rel-src", "rel-home", "rel-elsewhere", "rel-cache"]);
    fs::write(src.join("a.txt"), b"here").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"))
        .args(["sync", "receive", "inside/it"])
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .current_dir(&elsewhere)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pipes = Pipes { to: child.stdin.take().unwrap(), from: child.stdout.take().unwrap() };
    send(pipes, &FolderSource::new(&src), Options::default()).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(fs::read(home.join("inside/it/a.txt")).unwrap(), b"here");
    assert!(!elsewhere.join("inside").exists());
}

/// A file sent by its own path: its folder, and it alone, by its name
/// exactly (a `*` in it is itself, not a pattern taking its neighbour).
#[test]
fn a_single_file_is_sent_by_its_path() {
    let (_fixture, [src, dst, cache]) = folders(["one-src", "one-dst", "one-cache"]);
    fs::write(src.join("a*b.txt"), b"this one").unwrap();
    fs::write(src.join("axb.txt"), b"not this").unwrap();
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/c.txt"), b"nor this").unwrap();
    let (mut child, pipes) = helper(&["send", src.join("a*b.txt").to_str().unwrap()], &cache);
    let got = receive(pipes, &dst, Options { scoped: true, ..Default::default() }).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(got.errors.is_empty(), "{:?}", got.errors);
    assert_eq!(tree(&dst), vec![("a*b.txt".to_owned(), b"this one".to_vec())]);
}

/// The watch: "watching", then "changed" once a change settles (a file
/// made, a folder made and a file in it), at most five seconds after the
/// first while changes go on, "gone" when its folder goes; it ends when
/// its input closes.
#[test]
fn a_folder_watched_says_when_it_changed() {
    use std::io::BufRead;
    use std::time::{Duration, Instant};
    let (_fixture, [root, cache]) = folders(["watch-root", "watch-cache"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"))
        .args(["sync", "watch", root.to_str().unwrap(), "--settle", "150"])
        .env("XDG_CACHE_HOME", &cache)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in io::BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send((line, Instant::now()));
        }
    });
    let next = |within: u64| rx.recv_timeout(Duration::from_millis(within)).map(|(l, _)| l).ok();
    assert_eq!(next(3000).as_deref(), Some("watching"));
    fs::write(root.join("a.txt"), b"one").unwrap();
    assert_eq!(next(3000).as_deref(), Some("changed"));
    assert_eq!(next(400), None, "said once");
    fs::create_dir_all(root.join("new/deeper")).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    fs::write(root.join("new/deeper/b.txt"), b"two").unwrap();
    assert_eq!(next(3000).as_deref(), Some("changed"));
    // Written to all the time: said within its longest wait all the same.
    let began = Instant::now();
    let mut said = None;
    while began.elapsed() < Duration::from_secs(8) && said.is_none() {
        fs::OpenOptions::new().append(true).open(root.join("a.txt")).unwrap().write_all(b".").unwrap();
        said = rx.recv_timeout(Duration::from_millis(50)).ok();
    }
    let took = began.elapsed();
    assert!(said.is_some_and(|(l, _)| l == "changed") && took < Duration::from_millis(6500), "said while it went on, after {took:?}");
    std::thread::sleep(Duration::from_millis(400));
    while rx.try_recv().is_ok() {}
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(next(3000).as_deref(), Some("gone"));
    assert!(!child.wait().unwrap().success());
    // Its input closed: it ends.
    let (_again, watched) = scratch::new("watch-again");
    let mut again = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).args(["sync", "watch", watched.to_str().unwrap()]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    drop(again.stdin.take());
    let ended = Instant::now();
    while again.try_wait().unwrap().is_none() {
        assert!(ended.elapsed() < Duration::from_secs(3), "went on after its input closed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `index`, `mutate`, `send --only` / `--only-file`, and `watch --shallow`:
/// the pieces two-way sync builds on.
#[test]
fn index_mutate_and_only_work_together() {
    let (_fixture, [src, dst, cache]) = folders(["tw-src", "tw-dst", "tw-cache"]);
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    fs::write(src.join("sub/b.txt"), b"beta").unwrap();
    fs::write(src.join("skip.tmp"), b"ignored").unwrap();

    // `index`: emits a valid framed index respecting --exclude and --shallow.
    let out = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).args(["sync", "index", src.to_str().unwrap(), "--exclude", "*.tmp"]).env("XDG_CACHE_HOME", &cache).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let idx = olo_rex_sync::twoway::decode_index_frame(&out.stdout[..]).unwrap();
    assert!(idx.entries.contains_key("a.txt"));
    assert!(idx.entries.contains_key("sub/b.txt"));
    assert!(!idx.entries.contains_key("skip.tmp"));

    let out_shallow = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).args(["sync", "index", src.to_str().unwrap(), "--shallow", "--no-cache"]).env("XDG_CACHE_HOME", &cache).output().unwrap();
    assert!(out_shallow.status.success());
    let idx_s = olo_rex_sync::twoway::decode_index_frame(&out_shallow.stdout[..]).unwrap();
    assert!(idx_s.entries.contains_key("a.txt"));
    assert!(!idx_s.entries.contains_key("sub/b.txt"));

    // `mutate`: copies a file to a conflict name, removes a file, creates a dir.
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).args(["sync", "mutate", src.to_str().unwrap()]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(br#"{"copy":[["a.txt","a.conflict-host-20261125-100000.txt"]],"remove":["skip.tmp"],"mkdir":[["fresh/dir",493]]}"#).unwrap();
    let res = child.wait_with_output().unwrap();
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    assert_eq!(fs::read(src.join("a.conflict-host-20261125-100000.txt")).unwrap(), b"alpha");
    assert!(!src.join("skip.tmp").exists());
    assert!(src.join("fresh/dir").is_dir());

    // `send --only-file`: pulls only the named paths and unlinks the list file.
    let only_file = cache.join("only.list");
    fs::write(&only_file, b"sub/b.txt\0a.conflict-host-20261125-100000.txt\0").unwrap();
    let (mut child, pipes) = helper(&["send", src.to_str().unwrap(), "--no-cache", "--only-file", only_file.to_str().unwrap()], &cache);
    let got = receive(pipes, &dst, Options { scoped: true, ..Default::default() }).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(got.errors.is_empty(), "{:?}", got.errors);
    assert!(!only_file.exists(), "--only-file should be unlinked");
    assert_eq!(tree(&dst), vec![("a.conflict-host-20261125-100000.txt".to_owned(), b"alpha".to_vec()), ("sub/b.txt".to_owned(), b"beta".to_vec())]);

}

/// A mistake in what it is asked is said, never a session begun.
#[test]
fn what_it_isnt_asked_right_it_says() {
    let (_fixture, cache) = scratch::new("usage");
    for args in [vec!["receive"], vec!["copy", "x"], vec!["receive", "x", "--bogus"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).arg("sync").args(&args).env("XDG_CACHE_HOME", &cache).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}: the session's output holds nothing else");
        assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"), "{args:?}");
    }
}

/// `olo-rex-link fs`: list, stat, mkdir (--unique), rename (--unique), copy,
/// write (--unique), read, and remove (with root/$HOME protection).
#[test]
fn fs_subcommands_round_trip() {
    let (_fixture, dir) = scratch::new("fs-ops");
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).arg("fs").args(args).output().unwrap();
    let json = |args: &[&str]| -> serde_json::Value {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stdout));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // mkdir + mkdir --unique
    let mk1 = json(&["mkdir", dir.join("New Folder").to_str().unwrap(), "--unique"]);
    assert_eq!(mk1["path"].as_str(), Some(dir.join("New Folder").to_str().unwrap()));
    let mk2 = json(&["mkdir", dir.join("New Folder").to_str().unwrap(), "--unique"]);
    assert_eq!(mk2["path"].as_str(), Some(dir.join("New Folder 2").to_str().unwrap()));

    // write + write --unique + read
    let mut w =
        Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).args(["fs", "write", dir.join("note.txt").to_str().unwrap(), "--unique"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    w.stdin.take().unwrap().write_all(b"hello rex tracker").unwrap();
    let w_out = w.wait_with_output().unwrap();
    assert!(w_out.status.success());
    let read_out = run(&["read", dir.join("note.txt").to_str().unwrap()]);
    assert!(read_out.status.success());
    assert_eq!(read_out.stdout, b"hello rex tracker");

    // copy + rename --unique
    let cp = json(&["copy", dir.join("note.txt").to_str().unwrap(), dir.join("note copy.txt").to_str().unwrap()]);
    assert_eq!(cp["path"].as_str(), Some(dir.join("note copy.txt").to_str().unwrap()));
    let mv = json(&["rename", dir.join("note copy.txt").to_str().unwrap(), dir.join("New Folder/moved.txt").to_str().unwrap(), "--unique"]);
    assert_eq!(mv["path"].as_str(), Some(dir.join("New Folder/moved.txt").to_str().unwrap()));

    // list (hidden filtering + free_bytes)
    fs::write(dir.join(".secret"), b"x").unwrap();
    let ls = json(&["list", dir.to_str().unwrap()]);
    assert!(ls["free_bytes"].as_u64().is_some());
    let names: Vec<&str> = ls["entries"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
    assert!(names.contains(&"note.txt") && names.contains(&"New Folder") && !names.contains(&".secret"));
    let ls_h = json(&["list", dir.to_str().unwrap(), "--hidden"]);
    assert!(ls_h["entries"].as_array().unwrap().iter().any(|e| e["name"].as_str() == Some(".secret")));

    // stat + remove
    let st = json(&["stat", dir.join("New Folder/moved.txt").to_str().unwrap()]);
    assert_eq!(st["exists"].as_bool(), Some(true));
    assert_eq!(st["entry"]["size"].as_u64(), Some(17));
    let _ = json(&["remove", dir.join("New Folder").to_str().unwrap()]);
    let st_gone = json(&["stat", dir.join("New Folder").to_str().unwrap()]);
    assert_eq!(st_gone["exists"].as_bool(), Some(false));

    // Refuses removing root
    let root_rm = run(&["remove", "/"]);
    assert!(!root_rm.status.success());

}

#[test]
fn fs_follows_a_directory_link_before_stepping_to_its_parent() {
    let (_fixture, dir) = scratch::new("fs-link-parent");
    let home = dir.join("home");
    fs::create_dir_all(home.join("inbox")).unwrap();
    std::os::unix::fs::symlink(home.join("inbox"), dir.join("desk")).unwrap();
    fs::write(home.join("note"), b"from the host folder").unwrap();
    fs::write(dir.join("note"), b"another folder").unwrap();
    let run = |op: &str, path: &Path| Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).env_clear().env("HOME", &home).current_dir(&dir).arg("fs").arg(op).arg(path).output().unwrap();
    let parent = dir.join("desk/..");
    let read = run("read", &parent.join("note"));
    assert!(read.status.success(), "{}", String::from_utf8_lossy(&read.stderr));
    assert_eq!(read.stdout, fs::read(parent.join("note")).unwrap());
    let missing = run("read", &dir.join("missing/../note"));
    assert!(!missing.status.success() && missing.stdout.is_empty());
    // As in an ordinary folder listing, the final entry remains
    // the link even when the terminal supplied a trailing slash.
    let link = run("stat", &dir.join("desk/"));
    assert!(link.status.success());
    let metadata: serde_json::Value = serde_json::from_slice(&link.stdout).unwrap();
    assert_eq!(metadata["entry"]["is_link"], true);
    assert!(!run("remove", &parent).status.success());
    assert_eq!(fs::read(home.join("note")).unwrap(), b"from the host folder");
}

#[test]
fn fs_lists_a_literal_replacement_character_without_aliasing_another_file() {
    use std::os::unix::ffi::OsStrExt;
    let (_fixture, dir) = scratch::new("fs-byte-names");
    let real = "note\u{fffd}.txt";
    fs::write(dir.join(real), b"only this one").unwrap();
    fs::write(dir.join(std::ffi::OsStr::from_bytes(b"note\xff.txt")), b"other").unwrap();
    fs::write(dir.join("Notes.txt"), b"plain").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_olo-rex-link")).env_clear().env("HOME", &dir).current_dir(&dir).args(["fs", "list", "~"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let entries = reply["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["name"] == "Notes.txt"));
    let names = entries.iter().filter(|e| e["name"] == real).collect::<Vec<_>>();
    assert_eq!(names.len(), 1, "{entries:?}");
    assert_eq!(names[0]["size"], 13);
    assert_eq!(reply["omitted_names"], 1);
}

/// A save that is cut short on its way (its time run out, the link
/// lost) ends the helper's input like a whole one: with the file's
/// length said (`--len`, as Rex says it) what came is not put in the
/// file's place, and the helper says so. (Without it the host's file
/// became the part that had come. A code review, 2026-11-27.)
#[test]
fn a_file_cut_short_on_its_way_is_not_put_in_place() {
    use std::io::Write;
    let (_fixture, dir) = scratch::new("cut");
    let file = dir.join("notes.txt");
    std::fs::write(&file, "the whole of it").unwrap();
    let write = |came: &[u8], len: &str| {
        let mut helper = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"))
            .args(["fs", "write", file.to_str().unwrap(), "--len", len])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        helper.stdin.take().unwrap().write_all(came).unwrap();
        let out = helper.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    };
    let (code, said) = write(b"the wh", "15");
    assert!(code != Some(0) && said.contains("6 of 15 bytes came"), "{code:?} {said}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "the whole of it");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "a part was left beside it");
    // Excess data is rejected immediately with invalid data, leaving destination intact and zero temp files.
    let (code, said) = write(b"the whole of it plus excess", "15");
    assert!(code != Some(0) && said.contains("more than 15 bytes came"), "{code:?} {said}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "the whole of it");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "a part was left beside it");
    let (code, said) = write(b"another whole 1", "15");
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "another whole 1");
    // Concurrent `fs write --unique` invocations must publish distinct files without overwriting.
    let unique_base = dir.join("shot.png");
    let outs: Vec<serde_json::Value> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..6)
            .map(|i| {
                let target = unique_base.clone();
                s.spawn(move || {
                    let body = format!("img-{i}");
                    let mut h = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"))
                        .args(["fs", "write", target.to_str().unwrap(), "--unique", "--len", &body.len().to_string()])
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .unwrap();
                    h.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
                    let out = h.wait_with_output().unwrap();
                    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
                    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                    let p = v["path"].as_str().unwrap().to_owned();
                    assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
                    v
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let distinct: std::collections::HashSet<String> = outs.iter().map(|v| v["path"].as_str().unwrap().to_owned()).collect();
    assert_eq!(distinct.len(), 6, "concurrent --unique writes collided: {outs:?}");
}
