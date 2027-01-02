//! What the tests of Ask for a Change, App Update and the bar above a
//! document share: an installed app, what Claude Code would send for it,
//! and the person's clicks and keys. A test that uses it runs in a program
//! of its own, where no Claude Code, Rex server or service of the person
//! who runs it can be found.

use std::{
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use olo_kit::{View, WindowHandle, commands::UiNode, lint, point, px};
use otalk_check::{Fixture, StopFlag};
use otalk_package::{Draft, Package, Registry};
use otalk_tools::{
    Client, PreparedPreview,
    requests::{self, CheckedReply, ReviewToken},
};
use serde_json::{Value, json};

use crate::{ChangeRequest, Desktop, Permission, ReviewWindow, TrustedHost, agent};

/// The home of a program of this test's own, with an app running in it. None
/// in the program that started it, once the test has passed there.
pub(crate) fn alone() -> Option<PathBuf> {
    let scratch = tempfile::Builder::new().prefix("otalk-request-").tempdir_in("/var/tmp").unwrap();
    let ran = lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = scratch.path();
        std::fs::DirBuilder::new().mode(0o700).create(home.join("run")).unwrap();
        child.env_clear().env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        child.envs(std::env::var_os("LD_LIBRARY_PATH").map(|path| ("LD_LIBRARY_PATH", path)));
        child.env("HOME", home).env("TMPDIR", home).env("PATH", home.join("bin")).env("XDG_RUNTIME_DIR", home.join("run")).env("REX_SERVER_SOCKET", home.join("absent.sock"));
        child.env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
        for bus in ["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"] {
            child.env(bus, format!("unix:path={}", home.join("absent").display()));
        }
    });
    if ran.is_some() {
        return None;
    }
    // Agents reach the windows of a whole app only.
    let (started, starts) = mpsc::channel();
    std::thread::spawn(move || {
        olo_kit::run("olo.otalk-test", move |_| {
            olo_kit::stay_resident();
            let _ = started.send(());
        });
    });
    starts.recv_timeout(lint::HANG_GUARD).expect("the app of the test didn't start");
    Some(PathBuf::from(std::env::var_os("HOME").unwrap()))
}

/// An app in a profile of its own. It is its own host too, and does what
/// the OTalk host does with the tools.
#[derive(Clone)]
pub(crate) struct Installed {
    pub(crate) app: String,
    pub(crate) profile: PathBuf,
    pub(crate) registry: Registry,
}

impl Installed {
    /// The counter of the guide.
    pub(crate) fn counter(home: &Path) -> Result<Arc<Self>> {
        Self::new(home, |registry| registry.propose(Package::create("counter", "Counter", "olo")?))
    }

    pub(crate) fn new(home: &Path, first: impl FnOnce(&Registry) -> Result<Draft>) -> Result<Arc<Self>> {
        let profile = home.join("otalk");
        std::fs::create_dir(&profile)?;
        let registry = Registry::new(&profile);
        let first = first(&registry)?;
        otalk_tools::activate(&registry, &first, "install")?;
        Ok(Arc::new(Self { app: first.base.manifest.id.clone(), profile, registry }))
    }

    pub(crate) fn revision(&self) -> String {
        self.registry.status(&self.app).unwrap().revision
    }

    /// The source of the app as it is installed.
    pub(crate) fn source(&self) -> String {
        String::from_utf8(self.registry.edit(&self.app).unwrap().base.files["app.otalk"].clone()).unwrap()
    }

    /// The requests that Claude Code can still answer, each with its words.
    pub(crate) fn waiting(&self) -> Vec<(String, String)> {
        let pending = requests::pending(&self.registry, &self.app).unwrap();
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        pending["requests"].as_array().unwrap().iter().map(|item| (text(&item["id"]), text(&item["text"]))).collect()
    }

    /// What the release of January 1, 2027 left in the profile: a request
    /// that an agent can have, or only the words for one.
    pub(crate) fn left_by_january(&self, words: &str, sent: bool) -> Result<String> {
        let (id, base) = ("window-4-5-6", self.revision());
        if sent {
            requests::ask(&self.registry, &self.app, id, &base, None, words)?;
        }
        let question = json!({"request":{"id":id,"base":base,"rule":null,"text":words},"sent":sent,"local":true});
        let work = json!({"app":self.app,"path":"app.otalk","base":base,"files":{},"edits":[],"question":question});
        // A window that closed a moment ago can still be writing its own.
        olo_kit::store::flush();
        std::fs::write(self.profile.join(&self.app).join("source-draft.json"), work.to_string())?;
        Ok(id.into())
    }

    /// Send a message with the one command that Claude Code has for a
    /// question, and read the answer.
    pub(crate) fn send(&self, question: &str, mut message: Value) -> Value {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        message["version"] = json!(1);
        message["id"] = json!(format!("step-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        message["app"] = json!(self.app);
        message["base"] = json!(self.revision());
        let client = Client::new(&self.profile).for_question(&self.app, question);
        serde_json::from_str(&client.json(&message.to_string())).unwrap()
    }

    /// Answer a question about the counter with a checked draft that shows
    /// `hint` under the button.
    pub(crate) fn draft(&self, question: &str, hint: &str) -> String {
        const ANCHOR: &str = "// @anchor buttons";
        let made = self.send(question, json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":ANCHOR,"new":format!("Text(\"{hint}\", name: \"hint\")\n            {ANCHOR}")}]}));
        assert_eq!(made["result"]["valid"], true, "{made:#}");
        let draft = made["result"]["draft"].as_str().unwrap().to_owned();
        let sent = self.send(question, json!({"op":"reply","request":question,"draft":draft,"summary":format!("A hint says “{hint}”")}));
        assert_eq!(sent["ok"], true, "{sent:#}");
        draft
    }

    fn version(&self, draft: &Draft) -> Result<Desktop> {
        let mut fixture = Fixture::default();
        let PreparedPreview { program, dependencies, effective } = PreparedPreview::new(&self.registry, draft, &mut fixture)?;
        let desktop = Desktop::comparison("olo.otalk.preview", &draft.base.manifest.name, move |stop| {
            let (mut runtime, _) = otalk_check::interactive(program.clone(), &fixture, &dependencies)?;
            runtime.set_cancel(stop);
            Ok((runtime, Vec::new()))
        });
        Ok(desktop.assets(effective.assets))
    }
}

impl TrustedHost for Installed {
    fn compare(&self, _: &str) -> Result<String> {
        unreachable!()
    }

    fn compare_live(&self, reply: &CheckedReply, _: &ReviewToken, _: StopFlag) -> Result<Box<[Desktop; 2]>> {
        Ok(Box::new([self.version(&self.registry.edit(&self.app)?)?, self.version(&self.registry.load(&self.app, &reply.draft)?)?]))
    }

    fn stop_preview(&self, _: &str) -> Result<()> {
        unreachable!()
    }

    fn permissions(&self) -> Result<Vec<Permission>> {
        unreachable!()
    }

    fn review(&self, _: &str, _: bool, _: ReviewWindow) -> Result<()> {
        unreachable!()
    }

    fn ask(&self, request: &ChangeRequest) -> Result<Option<String>> {
        Ok(self.ask_with_summary(request)?.map(|reply| reply.draft))
    }

    fn ask_with_summary(&self, request: &ChangeRequest) -> Result<Option<CheckedReply>> {
        requests::ask_with_summary(&self.registry, &self.app, &request.id, &request.base, request.rule.as_deref(), &request.text)
    }

    fn agent_request(&self, request: &ChangeRequest, _: &AtomicBool) -> Result<agent::Request> {
        Ok(agent::Request {
            launch: Arc::new(|| anyhow::bail!("No test starts Claude Code.")),
            handoff: olo_rex_manage::Otalk { title: self.app.clone(), prompt: request.text.clone(), folder: self.profile.clone() },
            profile: self.profile.clone(),
            id: agent::request_id(&self.app, &request.id),
            question: Some(agent::Question { app: self.app.clone(), id: request.id.clone(), base: request.base.clone() }),
            again: "Go on.".into(),
            allow: Vec::new(),
        })
    }
}

/// Waits until the window shows a node that `is`, and gives it.
pub(crate) fn node<V: View>(window: &WindowHandle<V>, what: &str, is: impl Fn(&UiNode) -> bool + Clone + Send + 'static) -> UiNode {
    let shown = is.clone();
    lint::until_drawn(window, what, move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| !n.offscreen && shown(n)));
    lint::drawn(window, move |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| !n.offscreen && is(n))).unwrap_or_else(|| panic!("{what} went away"))
}

/// Waits until the window says `words`.
pub(crate) fn shows<V: View>(window: &WindowHandle<V>, words: &str) {
    let said = words.to_owned();
    node(window, words, move |n| [&n.name, &n.value].into_iter().flatten().any(|text| text.contains(&said)));
}

/// The person clicks the button or the tab `name`, once it can be pressed.
pub(crate) fn click<V: View>(window: &WindowHandle<V>, name: &str) {
    let label = name.to_owned();
    let n = node(window, name, move |n| n.enabled && n.clickable && n.name.as_deref() == Some(label.as_str()));
    heard(lint::drawn(window, move |cx| cx.headless_click(point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0)))));
}

pub(crate) fn key<V: View>(window: &WindowHandle<V>, keys: &'static str) {
    heard(lint::drawn(window, move |cx| cx.headless_key(keys)));
}

/// The window has the click or the key. It can close with it.
fn heard(input: mpsc::Receiver<()>) {
    assert_ne!(input.recv_timeout(lint::DRAWN_GUARD), Err(mpsc::RecvTimeoutError::Timeout), "the window didn't take the input");
}

/// Another window is in front of this one, or none is.
pub(crate) fn in_front<V: View>(window: &WindowHandle<V>, front: bool) {
    window.with(move |cx| cx.headless_active(front));
    lint::until_drawn(window, "the window in front", move |_, cx| cx.is_window_active() == front);
}

/// Lets the window finish what it was told, and what that sent to it.
pub(crate) fn finish<V: View>(window: &WindowHandle<V>) {
    for _ in 0..2 {
        lint::drawn(window, |_| ());
    }
}

/// The person closes the window.
pub(crate) fn close<V: View>(window: &WindowHandle<V>) {
    window.with(|cx| cx.request_close());
    closed(window);
}

pub(crate) fn closed<V: View>(window: &WindowHandle<V>) {
    let deadline = Instant::now() + lint::DRAWN_GUARD;
    while window.is_open() {
        assert!(Instant::now() < deadline, "the window stayed open");
        std::thread::sleep(Duration::from_millis(5));
    }
}
