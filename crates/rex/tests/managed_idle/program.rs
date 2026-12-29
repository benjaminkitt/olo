//! A fresh program reports its own restart arguments. The server is
//! disposable, uses no trust rules from the host and never restores a job.
use super::*;
use olo_rex_client::{ApiRange, ControlEvent, ControlEventEnvelope, ProcessOwner, ProgramResumeRecord};
use tokio::sync::mpsc::UnboundedReceiver;

const TEST: &str = "program::a_program_registers_replaces_and_clears_its_own_resume_record";
type Events = UnboundedReceiver<ControlEventEnvelope>;

#[tokio::test]
#[ignore = "needs the four verified executables in OLO_REX_TEST_BUILDS and unprivileged Bubblewrap"]
async fn a_program_registers_replaces_and_clears_its_own_resume_record() -> Result {
    if env::current_exe()? == Path::new("/suite") {
        assert_ne!(unsafe { libc::geteuid() }, 0);
        assert_eq!(env::var("HOME")?, HOME);
        assert_eq!(env::current_dir()?, Path::new(HOME));
        assert_eq!(fs::read("/etc/passwd")?, fs::read("/work/etc/passwd")?);
        let pin = fs::read_to_string("/work/fixture")?;
        let mode = fs::read_to_string("/work/mode")?;
        timeout(Duration::from_secs(35), exercise(&pin, &mode)).await??;
        fs::write("/work/passed", b"ok")?;
        return Ok(());
    }

    let pins = PathBuf::from(env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    assert!(pins.is_absolute() && pins.canonicalize()? == pins && !pins.starts_with("/usr") && !pins.starts_with("/opt"));
    let mut failures = 0;
    for (version, maximum) in PREVIOUS.iter().map(|&(v, r, _)| (v, r)).chain([(TARGET, 75)]) {
        let bin = pins.join(version).join("rex");
        assert!(bin.symlink_metadata()?.is_file() && bin.canonicalize()? == bin);
        // Each variant starts once with a separate empty state folder.
        for (mode, outcome) in
            [("no-restore", "no reporting capability and no records"), ("direct", "PTY completed the report and no records appeared"), ("shell", "registered, replaced, reread and cleared")]
        {
            let scratch = test_dir::new("rex-report-");
            let dir = scratch.path();
            let mut run = isolated(dir, unsafe { libc::geteuid() }, unsafe { libc::getegid() }, "fixture")?;
            fs::write(dir.join("fixture"), format!("{version} {maximum}"))?;
            fs::write(dir.join("mode"), mode)?;
            fs::copy("tests/managed_idle/reporter.py", dir.join("reporter.py"))?;
            let ok = run
                .arg("--ro-bind")
                .arg(env::current_exe()?)
                .arg("/suite")
                .arg("--ro-bind")
                .arg(&bin)
                .arg("/work/rex")
                .args([
                    "--ro-bind",
                    "/usr/bin/python3",
                    "/usr/bin/python3",
                    "--ro-bind",
                    "/usr/bin/sh",
                    "/usr/bin/sh",
                    "--clearenv",
                    "--setenv",
                    "HOME",
                    HOME,
                    "--setenv",
                    "SHELL",
                    "/bin/sh",
                    "--setenv",
                    "PATH",
                    "/usr/bin:/bin",
                    "--setenv",
                    "LANG",
                    "C.UTF-8",
                    "--setenv",
                    "XDG_RUNTIME_DIR",
                    "/work/run",
                    "--setenv",
                    "XDG_STATE_HOME",
                    "/work/state",
                    "--chdir",
                    HOME,
                    "--",
                    "/suite",
                    "--ignored",
                    "--exact",
                    TEST,
                    "--nocapture",
                ])
                .stdin(Stdio::null())
                .status()?;
            if !ok.success() {
                eprintln!("FAILED private Program Resume {version} {mode}");
                failures += 1;
                continue;
            }
            assert_eq!(fs::read(dir.join("passed"))?, b"ok");
            eprintln!("PASS {version} API {maximum} {mode} {outcome}");
        }
    }
    assert_eq!(failures, 0, "a private Program Resume fixture failed");
    Ok(())
}

async fn reader(sid: &str, revision: u32) -> Result<(ControlClient, Events)> {
    let stream = UnixStream::connect(SOCKET).await?;
    let (peer, events) = ControlClient::connect_with_range(stream, "localhost", ClientIdentity::olo_rex(None), None, ApiRange::pinned(revision)).await?;
    assert_eq!(peer.api_revision(), revision);
    peer.session_attach(sid).await?;
    peer.block_creator_list().await?;
    Ok((peer, events))
}

async fn changed(peer: &ControlClient, events: &mut Events, sid: &str, bid: &str, step: &str) -> Result<Vec<ProgramResumeRecord>> {
    let why = if step == "clear" { "clear" } else { "report" };
    let result = timeout(Duration::from_secs(5), async {
        while let Some(envelope) = events.recv().await {
            let ControlEvent::BlockEvent { session_id, block_id, creator_name, name, payload } = envelope.event else { continue };
            if session_id != sid || block_id != bid || creator_name != "com.superlogical.terminal" || name != "program_resume_changed" {
                continue;
            }
            assert!(payload["reason"] == why, "unexpected registration change");
            let items = payload["records"].as_array().ok_or("no resume list")?;
            for item in items {
                for field in ["command", "reported_command", "env"] {
                    assert!(item[field].is_null() || item[field].as_array().is_some_and(Vec::is_empty), "a private field reached a change event");
                }
            }
            return Ok(serde_json::from_value(payload["records"].clone())?);
        }
        Err::<_, Box<dyn std::error::Error>>("the private reader disconnected".into())
    })
    .await;
    if let Ok(answer) = result {
        return answer;
    }
    let marked = |phase: &str| Path::new("/work").join(format!("{phase}-{step}")).is_file();
    let listed = peer.terminal_program_resume_records(sid, bid).await.ok().map(|v| v.payload.len());
    let screen = peer.terminal_format(sid, bid, "text").await.ok().is_some_and(|v| v.payload.contains(&format!("complete-{step}")));
    let canonical = peer.terminal_input_mode(sid, bid).await.ok().map(|v| v.payload.canonical);
    eprintln!("Timeout {step} input={} emitted={} screen={} canonical={canonical:?} listed={listed:?}", marked("input"), marked("sent"), screen);
    Err("no program resume event".into())
}

fn summary(records: &[ProgramResumeRecord], pid: u32, folder: &str) {
    assert!(records.len() == 1, "expected one record");
    let row = &records[0];
    assert!(row.owner.pid == pid && row.chosen, "the recording program was not selected");
    assert!(row.program == "python3" && row.cwd.as_deref() == Some(folder));
    assert!(!row.trusted && row.rule.is_none(), "the fixture must not be automatically trusted");
}

async fn inspect(ctrl: &ControlClient, sid: &str, bid: &str, pid: u32, folder: &str, page: &str) -> Result<ProcessOwner> {
    let records = ctrl.terminal_program_resume_records(sid, bid).await?.payload;
    summary(&records, pid, folder);
    let row = &records[0];
    // Keep all arguments out of failure messages, including these synthetic values.
    assert!(row.command == ["/usr/bin/python3", "-IB", "/work/reporter.py", "--page", page]);
    assert!(row.env.is_empty());
    assert!(!format!("{row:?}").contains(page));
    Ok(row.owner.clone())
}

async fn exercise(expected: &str, mode: &str) -> Result {
    let address = format!("unix://{SOCKET}");
    assert!(matches!(mode, "direct" | "shell" | "no-restore"));
    assert!(fs::read_dir("/work/state")?.next().is_none());
    let child = Command::new("/work/rex")
        .args(["-S", &address, "server", "run", "--listen", &address, "--state-dir", "/work/state"])
        .args((mode == "no-restore").then_some("--restore=false"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let (mut server, writer) = ready(child, Path::new(SOCKET)).await?;
    let version = writer.server_version().await?.payload;
    assert_eq!(format!("{} {}", version.version, writer.api_revision()), expected);
    assert!(writer.session_list().await?.payload.is_empty());
    let mut options = json!({"cwd":HOME,"exit":{"on_completion":false}});
    if mode != "shell" {
        options["command"] = json!(["/usr/bin/python3", "-IB", "/work/reporter.py"]);
        options["shell"] = json!("none");
    }
    let session = writer.session_create(Some("Resume"), Some(options)).await?.payload;
    let sid = session["session_id"].as_str().ok_or("no session")?;
    let bid = session["initial_windows"][0]["block_ids"][0].as_str().ok_or("no program pane")?;
    writer.session_attach(sid).await?;
    writer.terminal_resize(sid, bid, 80, 24, None, None).await?;
    if mode == "shell" {
        // Use only this fresh test account's own empty shell and fixed program.
        writer.terminal_write(sid, bid, "exec /usr/bin/python3 -IB /work/reporter.py\r").await?;
    }
    timeout(Duration::from_secs(5), async {
        while !Path::new("ready").exists() && !Path::new("unsupported").exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the fixture program did not start")?;
    assert_eq!(Path::new("ready").is_file(), mode != "no-restore");
    assert_eq!(Path::new("unsupported").is_file(), mode == "no-restore");
    if mode == "shell" {
        registered(&writer, sid, bid).await?;
    } else {
        if mode == "direct" {
            direct(&writer, sid, bid).await?;
        }
        let (observer, _changes) = reader(sid, writer.api_revision()).await?;
        assert!(observer.terminal_program_resume_records(sid, bid).await?.payload.is_empty());
        observer.close();
    }
    writer.session_destroy(sid).await?;
    writer.call_raw("server.stop", Some(json!({"if_idle":true}))).await?;
    timeout(Duration::from_secs(5), server.wait()).await.map_err(|_| "timeout stopping the idle server")??;
    Ok(())
}

async fn direct(writer: &ControlClient, sid: &str, bid: &str) -> Result {
    let (first, _changes) = reader(sid, 24).await?;
    assert!(first.terminal_program_resume_records(sid, bid).await?.payload.is_empty());
    writer.terminal_write(sid, bid, "first\r").await?;
    // The reporter prints this line after writing the entire OSC. Wait until
    // the server has parsed the line before checking the empty record list.
    timeout(Duration::from_secs(5), async {
        loop {
            let screen = first.terminal_format(sid, bid, "text").await?.payload;
            if screen.contains("complete-first") {
                return Ok::<(), Box<dyn std::error::Error>>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the direct reporter did not complete its PTY report")??;
    assert!(Path::new("/work/input-first").is_file());
    assert!(Path::new("/work/sent-first").is_file());
    assert!(first.terminal_program_resume_records(sid, bid).await?.payload.is_empty());
    first.close();
    Ok(())
}

async fn registered(writer: &ControlClient, sid: &str, bid: &str) -> Result {
    let pid = writer.terminal_process(sid, bid).await?.payload.child.ok_or("no fixture process")?.pid;
    let (first, mut events) = reader(sid, 24).await?;
    assert!(first.terminal_program_resume_records(sid, bid).await?.payload.is_empty());
    writer.terminal_write(sid, bid, "first\r").await?;
    summary(&changed(&first, &mut events, sid, bid, "first").await?, pid, HOME);
    let owner = inspect(&first, sid, bid, pid, HOME, "first").await?;
    assert!(!owner.name.is_empty(), "the registration has no owner name");
    first.close();

    // No change occurred while this reader attached. Only a fresh query
    // can recover the current record without waiting for another report.
    let (current, mut events) = reader(sid, writer.api_revision()).await?;
    let process = current.terminal_process(sid, bid).await?.payload;
    assert!(
        process.last_exit.is_none() && process.child.iter().chain(process.foreground.iter()).any(|p| p.pid == owner.pid && p.name == owner.name),
        "the new reader could not match the reporting process"
    );
    assert!(inspect(&current, sid, bid, pid, HOME, "first").await? == owner, "the reader recovered a different owner");
    writer.terminal_write(sid, bid, "second\r").await?;
    let folder = "/work/home/second";
    summary(&changed(&current, &mut events, sid, bid, "second").await?, pid, folder);
    inspect(&current, sid, bid, pid, folder, "second").await?;
    writer.terminal_write(sid, bid, "clear\r").await?;
    assert!(changed(&current, &mut events, sid, bid, "clear").await?.is_empty());
    assert!(current.terminal_program_resume_records(sid, bid).await?.payload.is_empty());
    assert!(writer.terminal_process(sid, bid).await?.payload.child.ok_or("program exited before clear")?.pid == pid);
    current.close();
    Ok(())
}
