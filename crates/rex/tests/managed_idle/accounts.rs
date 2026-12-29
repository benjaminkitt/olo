//! Each account has its own user, process and network namespaces, passwd
//! file, home and socket. Only the read-only installation is shared.
//! This checks real server activation after replacement. It does not
//! exercise a PAM login, a package manager or a system service.

use super::*;
use upgrade::Upgrade;

const BEFORE: &str = "302dffb09e4e0eb955bbc43119cf75357cc2955008f6137c1d690d15ebd8a32f";
const AFTER: &str = "dc911c104f6d476d157f3206933bffaf6f375b8af8e984cffb29e629d75d509a";

fn stage(base: &Path, pins: &Path, version: &str, sha: &str) -> Result {
    let staged = base.join("bin/rex.new");
    fs::copy(pins.join(version).join("rex"), &staged)?;
    assert_eq!(digest(&staged)?, sha);
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fs::rename(staged, base.join("bin/rex"))?;
    Ok(())
}

struct Account {
    user: &'static str,
    uid: u32,
    socket: PathBuf,
    launcher: Command,
}

impl Account {
    fn new(base: &Path, user: &'static str, uid: u32) -> Result<Self> {
        let dir = base.join(user);
        fs::create_dir(&dir)?;
        let mut run = isolated(&dir, uid, uid, user)?;
        run.arg("--uid").arg(uid.to_string()).arg("--gid").arg(uid.to_string());
        run.arg("--ro-bind").arg(base.join("bin")).arg("/usr/local/bin");
        if Path::new("/usr/lib/systemd/system").is_dir() {
            run.arg("--ro-bind").arg(dir.join("empty")).arg("/usr/lib/systemd/system");
        }
        for tool in ["sh", "bash", "id"] {
            let path = format!("/usr/bin/{tool}");
            run.args(["--ro-bind", &path, &path]);
        }
        fs::create_dir_all(dir.join("home/.config/rex"))?;
        fs::write(dir.join("home/.config/rex/init.lua"), "-- private account\n")?;
        let url = format!("unix://{SOCKET}");
        run.args(["--clearenv", "--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin", "--setenv", "USER", user, "--setenv", "HOME", HOME, "--setenv", "SHELL", "/bin/sh"])
            .args(["--setenv", "XDG_RUNTIME_DIR", "/work/run", "--setenv", "XDG_STATE_HOME", "/work/state", "--setenv", "REX_SERVER_SOCKET", SOCKET])
            .args(["--chdir", HOME, "--", "/usr/local/bin/rex", "-S", &url, "server", "run", "--listen", &url, "--restore=false", "--exit-empty", "--state-dir", "/work/state", "--config", CONFIG])
            .stdin(Stdio::null());
        let mut launcher = Command::from(run);
        launcher.kill_on_drop(true);
        Ok(Self { user, uid, socket: dir.join("run/rex.sock"), launcher })
    }

    async fn start(&mut self) -> Result<Running> {
        let (child, control) = ready(self.launcher.spawn()?, &self.socket).await?;
        let (identity, _) = observe(&control).await?;
        let created = control.session_create(Some("Private shell"), Some(json!({"command":["/bin/sh"], "cwd": HOME}))).await?.payload;
        let session = created["session_id"].as_str().ok_or("no session")?.to_owned();
        let block = created["initial_windows"][0]["block_ids"][0].as_str().ok_or("no block")?.to_owned();
        control.session_attach(&session).await?;
        let ticket = control.data_connect(&session, &block, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
        let mut stream = TerminalDataStream::connect_hello(UnixStream::connect(&self.socket).await?, "localhost", &ticket).await?;
        let TerminalStreamFrame::Bytes(snapshot) = timeout(Duration::from_secs(8), stream.next_frame()).await?? else { return Err("no shell snapshot".into()) };
        assert!(snapshot.starts_with(b"GHOSTSNP"));
        let init = format!("test \"$(id -u)\" = {} && test \"$(id -un)\" = {} && saved={} && printf '\\005'\n", self.uid, self.user, self.uid);
        control.terminal_write(&session, &block, &init).await?;
        until(&mut stream, 5).await?;
        Ok(Running { child, control, session, block, stream, identity })
    }

    async fn activate(&mut self, previous: Running) -> Result<Running> {
        let instance = previous.identity.instance_id.clone();
        let host = previous.identity.host_id.clone();
        previous.finish().await?;
        let next = Box::pin(self.start()).await?;
        assert_ne!(instance, next.identity.instance_id);
        assert_eq!(host, next.identity.host_id);
        Ok(next)
    }
}

struct Running {
    child: Child,
    control: ControlClient,
    session: String,
    block: String,
    stream: TerminalDataStream<UnixStream>,
    identity: ServerStatus,
}

impl Running {
    async fn check(&mut self, account: &Account, expected: &str) -> Result<Runtime> {
        let (status, running) = observe(&self.control).await?;
        assert_eq!(status.instance_id, self.identity.instance_id);
        assert_eq!(status.session_count, 1);
        let (commit, maximum) = upgrade::verified_build(expected).ok_or("unknown release")?;
        assert_eq!((running.version.as_str(), running.commit.as_str(), running.maximum, running.selected), (expected, commit, maximum, maximum));
        self.control.terminal_write(&self.session, &self.block, &format!("test \"$saved\" = {} && printf '\\006'\n", account.uid)).await?;
        until(&mut self.stream, 6).await?;
        Ok(running)
    }

    async fn finish(self) -> Result {
        self.stream.close_clean().await;
        self.control.session_destroy(&self.session).await?;
        idle(self.child, self.control).await
    }
}

#[tokio::test]
#[ignore = "uses the two pinned executables in OLO_REX_UPGRADE_PINS and private user namespaces"]
async fn accounts_activate_the_same_replacement_only_after_their_own_idle_exit() -> Result {
    let pins = PathBuf::from(env::var_os("OLO_REX_UPGRADE_PINS").ok_or("missing pinned builds")?).canonicalize()?;
    let scratch = test_dir::with_limit("rx-accounts-", 72);
    let base = scratch.path();
    fs::create_dir(base.join("bin"))?;
    let old = PREVIOUS[0].0;
    stage(base, &pins, old, BEFORE)?;
    let mut alice = Account::new(base, "alice", 1201)?;
    let mut bo = Account::new(base, "bo", 1202)?;
    let mut waiting = Account::new(base, "waiting", 1203)?;
    let mut a = Box::pin(alice.start()).await?;
    let mut b = Box::pin(bo.start()).await?;
    a.check(&alice, old).await?;
    b.check(&bo, old).await?;
    assert!(!waiting.socket.exists());

    stage(base, &pins, TARGET, AFTER)?;
    let mut installed = Upgrade { version: TARGET.into(), commit: COMMIT.into(), ..Default::default() };
    installed.accounts = vec![(alice.user.into(), a.check(&alice, old).await?), (bo.user.into(), b.check(&bo, old).await?)];
    assert_eq!(installed.pending_accounts().collect::<Vec<_>>(), ["alice", "bo"]);
    assert!(!waiting.socket.exists());
    let mut first = Box::pin(waiting.start()).await?;
    installed.running = Some(first.check(&waiting, TARGET).await?);
    assert_eq!(installed.activation(), Activation::Active);

    let mut a = Box::pin(alice.activate(a)).await?;
    installed.accounts[0].1 = a.check(&alice, TARGET).await?;
    installed.accounts[1].1 = b.check(&bo, old).await?;
    installed.running = Some(installed.accounts[1].1.clone());
    assert_eq!(installed.activation(), Activation::Pending);
    assert_eq!(installed.pending_accounts().collect::<Vec<_>>(), ["bo"]);
    let mut b = Box::pin(bo.activate(b)).await?;
    installed.accounts[0].1 = a.check(&alice, TARGET).await?;
    installed.accounts[1].1 = b.check(&bo, TARGET).await?;
    installed.running = Some(installed.accounts[1].1.clone());
    assert_eq!(installed.activation(), Activation::Active);
    assert_eq!(installed.pending_accounts().count(), 0);
    tokio::try_join!(a.finish(), b.finish(), first.finish())?;
    eprintln!("PASS two independent account activations after idle and a first launch on the replacement");
    Ok(())
}
