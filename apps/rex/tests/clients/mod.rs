//! Both Olo Rex Clients, for the tests of either, in a home of their own
//! and without a display. One is the real program. The other is in another
//! package, so a copy of the test stands in for it.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, TryLockError},
    io::{BufRead as _, BufReader, ErrorKind, Write as _},
    os::unix::{
        fs::{DirBuilderExt as _, MetadataExt as _},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{PoisonError, RwLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use olo_kit::instance::Listener;
use olo_rex_manage::{
    Ask, Do, Light, Page, Tell, open,
    serving::{self, Client, Role, Serving},
};
use serde_json::{Value, json};

#[allow(dead_code)] // (Only the folder with a short name is used.)
#[path = "../../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../../tools/dev/test_live.rs"]
mod test_live;

/// What the alert says first. A client that ends without one logs it.
pub const ONLY_ONE: &str = "Only one Olo Rex Client can be open at a time";

/// A test has this long for all that it starts.
const GUARD: Duration = Duration::from_secs(180);

/// Set for a copy of a test that stands in for a client.
const STANDS_IN: &str = "OLO_TEST_REX_CLIENT";

const LISTENS: &str = "takes launches";

/// Taken to write while a program is copied, and to read while one
/// starts. A child has this process's open files until its own program
/// runs, and Linux doesn't start a program that is open for writing.
static COPIES: RwLock<()> = RwLock::new(());

fn copy_program(from: &Path, to: &Path) {
    let _alone = COPIES.write().unwrap_or_else(PoisonError::into_inner);
    fs::copy(from, to).unwrap();
}

/// How many of a client's windows are open. One that is still opening has
/// none of the client's menus.
pub fn opened(windows: &[String]) -> usize {
    windows.iter().filter(|window| window.contains("Agents")).count()
}

/// The release that the other client is from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Release {
    /// v2027.01.01 or earlier, where both clients could run. They take
    /// launches, but have no role.
    Older,
    This,
}

pub struct Home {
    folder: tempfile::TempDir,
    /// This computer's Rex server, as far as a client can tell. Nothing
    /// answers.
    server: UnixListener,
    started: Cell<u32>,
    gives_up: Instant,
}

/// The files in a home. One with text in it changes with its time.
pub type Files = BTreeMap<PathBuf, Option<(u64, i64, i64)>>;

impl Home {
    /// The home of somebody who hasn't opened Rex yet. (In a copy that
    /// stands in for a client this never returns.)
    pub fn new() -> Self {
        if let Ok(client) = std::env::var(STANDS_IN) {
            stand_in(&client);
        }
        // (OTalk's sockets have the longest names.)
        let folder = test_dir::with_limit("rex-", 107 - "/.local/share/olo/otalk/.run/offers-000000000000000000000000".len());
        for name in ["bin", "run", "tmp"] {
            DirBuilder::new().mode(0o700).create(folder.path().join(name)).unwrap();
        }
        let server = UnixListener::bind(folder.path().join("run/rex.sock")).unwrap();
        server.set_nonblocking(true).unwrap();
        Self { folder, server, started: Cell::new(0), gives_up: Instant::now() + GUARD }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// The person has added three hosts. Rex is to connect to one of them
    /// as it starts. None of them answers, so it keeps trying.
    pub fn save_hosts(&self) {
        let host = |name: &str, at_start: bool| json!({"id": name, "label": name, "endpoint": format!("unix://{}", self.path(name).display()), "auto_connect": at_start});
        fs::create_dir_all(self.path(".config/olo")).unwrap();
        fs::write(self.path(".config/olo/rex.json"), json!({"saved_hosts": [host("quay", false), host("tides", true), host("harbor", false)]}).to_string()).unwrap();
    }

    /// Puts a program that Cargo built in this home.
    pub fn install(&self, built: &str) -> PathBuf {
        let built = test_live::program(built);
        let program = self.path("bin").join(built.file_name().unwrap());
        if fs::hard_link(&built, &program).is_err() {
            copy_program(&built, &program);
        }
        program
    }

    /// `program` with `args`, on this home's desktop and with nothing of
    /// the person's.
    pub fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.args(args).env_clear().current_dir(self.folder.path()).stdin(Stdio::null()).stdout(Stdio::null());
        command.env("HOME", self.folder.path()).env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        for (name, path) in [("PATH", "bin"), ("XDG_RUNTIME_DIR", "run"), ("TMPDIR", "tmp"), ("OLO_SOCKET", "run/desk.sock"), ("REX_SERVER_SOCKET", "run/rex.sock"), ("OLO_REX_AGENTS_DIR", "none")] {
            command.env(name, self.path(path));
        }
        // (A program of a session runs itself again when it is upgraded.)
        command.env("WAYLAND_DISPLAY", "wayland-1").env("OLO_HEADLESS", "1").env("OLO_SESSION", "1");
        command.env("OLO_POOL_PORT", "0").env("OLO_POOL_PROXY_PORT", "0").env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
        // (A test program can need this to start.)
        if let Some(libraries) = std::env::var_os("LD_LIBRARY_PATH") {
            command.env("LD_LIBRARY_PATH", libraries);
        }
        command
    }

    pub fn start(&self, command: &mut Command) -> Program<'_> {
        self.started.set(self.started.get() + 1);
        let log = self.path(&format!("run/log-{}", self.started.get()));
        command.stderr(File::create(&log).unwrap());
        let child = {
            let _no_copy = COPIES.read().unwrap_or_else(PoisonError::into_inner);
            command.spawn().unwrap()
        };
        Program { child, log, home: self }
    }

    pub fn open(&self, program: &Path, args: &[&str]) -> Program<'_> {
        self.start(&mut self.command(program, args))
    }

    /// Starts `program` as the session starts a login item.
    pub fn log_in(&self, program: &Path, args: &[&str]) -> Program<'_> {
        self.start(self.command(program, args).env("OLO_LOGIN_ITEM", std::process::id().to_string()))
    }

    /// Starts the other client, as it is in `release`.
    pub fn other(&self, client: Client, release: Release) -> Other<'_> {
        let test = thread::current().name().unwrap().to_owned();
        let mut copy = self.command(&std::env::current_exe().unwrap(), &["--exact", &test, "--nocapture"]);
        copy.env(STANDS_IN, json!([client, release == Release::This]).to_string()).stdout(Stdio::piped());
        let mut program = self.start(&mut copy);
        let lines = BufReader::new(program.child.stdout.take().unwrap()).lines();
        let (tell, said) = mpsc::channel();
        thread::spawn(move || lines.map_while(Result::ok).try_for_each(|line| tell.send(line)));
        let other = Other { program, said };
        while other.says() != LISTENS {}
        other
    }

    /// The client with the role, as other programs read it.
    pub fn serving(&self) -> Serving {
        let role = File::open(self.path("run/olo-rex-serving-wayland-1.lock")).unwrap();
        assert!(matches!(role.try_lock_shared(), Err(TryLockError::WouldBlock)), "nobody has the role");
        serde_json::from_reader(role).unwrap()
    }

    /// The files here. Those that any program of the kit has (the socket
    /// for agents, pictures of icons) are left out, and so are the logs.
    pub fn files(&self) -> Files {
        let others = [".cache/olo/icons/", "run/olo-menus-", "run/log-"].map(|name| self.path(name).into_os_string().into_encoded_bytes());
        let (mut files, mut folders) = (Files::new(), vec![self.folder.path().to_owned()]);
        while let Some(folder) = folders.pop() {
            for path in fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path()) {
                // (One of those can go at any time.)
                let Ok(info) = fs::symlink_metadata(&path) else { continue };
                if info.is_dir() {
                    folders.push(path);
                } else if !others.iter().any(|name| path.as_os_str().as_encoded_bytes().starts_with(name)) {
                    files.insert(path, (info.len() > 0).then(|| (info.ino(), info.mtime(), info.mtime_nsec())));
                }
            }
        }
        files
    }

    /// Fails if a file has come, changed or gone since `before`, or if a
    /// program has connected to the Rex server.
    pub fn is_untouched(&self, before: &Files) {
        let now = self.files();
        let changed: BTreeSet<_> = before.keys().chain(now.keys()).filter(|path| before.get(*path) != now.get(*path)).collect();
        assert!(changed.is_empty(), "these files changed: {changed:#?}");
        assert_eq!(self.server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}

/// A program that ends with the test.
pub struct Program<'a> {
    child: Child,
    log: PathBuf,
    home: &'a Home,
}

impl Program<'_> {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Waits until its windows are as `ready` wants them. Each is the names
    /// of all that an agent reads in it, one to a line.
    pub fn shows(&mut self, what: &str, ready: impl Fn(&[String]) -> bool) -> Vec<String> {
        loop {
            let windows = self.windows();
            if ready(&windows) {
                return windows;
            }
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "it ended before {what} ({ended:?}):\n{}", self.log());
            self.waits_for(what);
        }
    }

    /// Chooses a command from the menus of one of its windows. (A program
    /// that quits for it may not answer.)
    pub fn choose(&self, command: &str) {
        self.ask(json!({ "invoke": command }));
    }

    pub fn quit(self) {
        self.choose("quit");
        let (status, log) = self.ends();
        assert!(status.success(), "{status}\n{log}");
    }

    /// The person connects one of the saved hosts by hand, and disconnects
    /// the one that Rex connects to as it starts.
    pub fn change_hosts(&self) {
        for what in [Do::Disconnect { host: "tides".into() }, Do::Connect { host: "harbor".into() }] {
            let ask = Ask::Do { id: 1, what };
            while self.manage(&ask) != Some(Tell::Done { id: 1 }) {
                self.waits_for("an answer about a host");
            }
        }
        self.has_hosts_as_left();
    }

    /// Waits until the hosts are as [`Program::change_hosts`] left them.
    pub fn has_hosts_as_left(&self) {
        self.has_hosts(Light::Off, Light::Waiting);
    }

    /// Waits until they are as [`Home::save_hosts`] has them.
    pub fn has_hosts_as_saved(&self) {
        self.has_hosts(Light::Waiting, Light::Off);
    }

    fn has_hosts(&self, tides: Light, harbor: Light) {
        loop {
            let said = self.manage(&Ask::Show(vec![Page::Hosts]));
            if let Some(Tell::Hosts(now)) = &said
                && [("quay", Light::Off), ("tides", tides), ("harbor", harbor)].iter().all(|host| now.rows.iter().any(|row| (row.key.as_str(), row.light) == *host))
            {
                return;
            }
            self.waits_for(&format!("tides {tides:?} and harbor {harbor:?}, not {said:?}"));
        }
    }

    /// An upgrade replaces its program. It is told so, and runs itself again
    /// in the same process.
    pub fn upgrade(&self) {
        let process = PathBuf::from(format!("/proc/{}", self.pid()));
        let program = fs::read_link(process.join("exe")).unwrap();
        let new = program.with_extension("new");
        copy_program(&program, &new);
        fs::rename(&new, &program).unwrap();
        // SAFETY: nothing has waited for this child yet, so the ID is its own.
        unsafe { libc::kill(self.pid() as i32, libc::SIGURG) };
        // (One that has ended since then has no environment.)
        let old = || fs::read(process.join("environ")).is_ok_and(|now| !now.is_empty() && !now.split(|byte| *byte == 0).any(|set| set == b"OLO_RESTARTED=1"));
        while old() {
            self.waits_for("the new program");
        }
    }

    /// Waits for it to end by itself. Gives its status and its log.
    pub fn ends(mut self) -> (ExitStatus, String) {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return (status, self.log());
            }
            self.waits_for("its end");
        }
    }

    fn waits_for(&self, what: &str) {
        assert!(Instant::now() < self.home.gives_up, "timed out waiting for {what}. Its windows: {:#?}\n{}", self.windows(), self.log());
        thread::sleep(Duration::from_millis(10));
    }

    fn windows(&self) -> Vec<String> {
        let trees = self.ask(json!({ "tree": true })).unwrap_or_default();
        let nodes = |tree: &Value| tree["nodes"].as_array().cloned().unwrap_or_default();
        trees.as_array().into_iter().flatten().map(|tree| nodes(tree).iter().filter_map(|node| node["name"].as_str()).collect::<Vec<_>>().join("\n")).collect()
    }

    /// What it answers an agent. None: it is starting.
    fn ask(&self, what: Value) -> Option<Value> {
        answer(&self.home.path(&format!("run/olo-menus-{}.sock", self.pid())), &what, 0)
    }

    /// What it answers Preferences, which it greets first. None: it is
    /// starting.
    fn manage(&self, what: &Ask) -> Option<Tell> {
        serde_json::from_value(answer(&self.home.path("run/olo-rex-manage.sock"), &json!(what), 1)?).ok()
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }
}

impl Drop for Program<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a program says at `socket` once it is asked for `what`, after
/// `first` other lines.
fn answer(socket: &Path, what: &Value, first: usize) -> Option<Value> {
    let mut socket = UnixStream::connect(socket).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    writeln!(socket, "{what}").ok()?;
    serde_json::from_str(&BufReader::new(socket).lines().nth(first)?.ok()?).ok()
}

/// The client that the package has no program of. To end it is to crash it.
pub struct Other<'a> {
    program: Program<'a>,
    said: mpsc::Receiver<String>,
}

impl Other<'_> {
    /// What the next launch asked it for.
    pub fn launch(&self) -> Vec<String> {
        serde_json::from_str(&self.says()).unwrap()
    }

    fn says(&self) -> String {
        let left = self.program.home.gives_up.saturating_duration_since(Instant::now());
        self.said.recv_timeout(left).unwrap_or_else(|_| panic!("the other client said nothing more:\n{}", self.program.log()))
    }
}

/// Does what the other client does, as far as this one can see.
fn stand_in(client: &str) -> ! {
    let (client, has_role): (Client, bool) = serde_json::from_str(client).unwrap();
    let id = match client {
        Client::Standalone => "olo.rex".to_owned(),
        Client::Otalk => {
            // (Its name comes from its profile.)
            DirBuilder::new().recursive(true).mode(0o700).create(olo_xdg::data_dir().join("otalk")).unwrap();
            open::entry(client).unwrap()
        }
    };
    let _role = has_role.then(|| {
        serving::note_start(client, false).unwrap();
        Role::take(client).unwrap().unwrap()
    });
    let launches = Listener::new(&id).unwrap();
    println!("\n{LISTENS}");
    loop {
        println!("{}", json!(launches.wait().unwrap().args));
    }
}
