//! More than one client of an Olo desktop can be attached to a host, such as
//! Olo Rex Client and a personal OTalk app. An `olo` command there asks one
//! of them, and none when two desktops are attached. Three programs make
//! that choice: `olo` in Rex's own Lua (`apps/rex/src/bridge_olo.lua`), and
//! `olo agent` and `olo-op` with `src/desktop.rs`. These tests run the first
//! two on a private server. `apps/op/tests/rex.rs` runs `olo-op`.

use std::{
    fs,
    process::{Output, Stdio},
    time::Duration,
};

use olo_rex_client::{ClientPerformRequested, ControlClient, ControlEvent, KeymapAction};
use olo_rex_link::desktop::{self, ENTRY};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

#[path = "../../rex/tests/scratch/mod.rs"]
mod scratch;
use scratch::{Events, Result, Scratch};

const OLO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/rex/src/bridge_olo.sh");
const LUA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/rex/src/bridge_olo.lua");
const SEVERAL: &str = "more than one Olo desktop is connected. Set REX_CLIENT to the client ID from rex client ls --json.";
const GUARD: Duration = Duration::from_secs(75);

/// One command of each program that chooses, and what it asks the desktop.
const COMMANDS: [(&[&str], &str); 2] = [(&["open", "https://example.com"], "olo.open"), (&["agent", "targets"], "olo.targets")];

/// A pane on a host that has the shipped `olo`.
struct Host {
    server: Scratch,
    session: String,
    block: String,
}

impl Host {
    async fn start() -> Result<Option<Self>> {
        let Some(server) = Scratch::start().await? else { return Ok(None) };
        fs::copy(OLO, server.dir.join("olo"))?;
        fs::copy(LUA, server.dir.join("olo.lua"))?;
        if let Some(rex) = std::env::var_os("OLO_REX_TEST_BIN") {
            std::os::unix::fs::symlink(rex, server.dir.join("rex"))?;
        }
        let (control, _events) = server.connect().await?;
        let (session, _, block) = server.session(&control, "Work").await?;
        control.close();
        Ok(Some(Self { server, session, block }))
    }

    async fn client(&self, words: Option<&str>) -> Result<Client> {
        let (control, events) = self.server.connect().await?;
        let client = Client { control, events };
        client.says(words).await?;
        client.control.session_attach(&self.session).await?;
        Ok(client)
    }

    fn olo(&self, args: &[&str], client: Option<&str>) -> Command {
        let dir = &self.server.dir;
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(dir.join("olo"))
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", format!("{}:/usr/local/bin:/usr/bin:/bin", dir.display()))
            .env("HOME", dir.join("home"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("TMPDIR", dir.join("tmp"))
            .env("REX_SERVER", format!("unix://{}", self.server.sock.display()))
            .env("REX_SERVER_SOCKET", &self.server.sock)
            .env("REX_BLOCK", &self.block)
            .env("OLO_REX_LINK", env!("CARGO_BIN_EXE_olo-rex-link"))
            .envs(client.map(|id| ("REX_CLIENT", id)))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    /// Every command asks `chosen`.
    async fn asks(&self, chosen: &mut Client, wanted: Option<&str>) -> Result {
        for (args, action) in COMMANDS {
            let out = meanwhile(self.olo(args, wanted), chosen.answers(action, json!({"ok":true,"stdout":"done\n"}))).await?;
            assert!(out.status.success() && out.stdout == b"done\n", "{args:?}: {out:?}");
        }
        Ok(())
    }

    /// Every command refuses, and none of `clients` is asked anything.
    async fn refuses(&self, clients: [&mut Client; 3]) -> Result {
        for (args, _) in COMMANDS {
            let out = self.olo(args, None).output().await?;
            assert!(out.status.code() == Some(69) && String::from_utf8_lossy(&out.stderr).contains(SEVERAL), "{args:?}: {out:?}");
        }
        for client in clients {
            // (The server's answer comes after all that it sent before.)
            client.control.server_version().await?;
            while let Ok(event) = client.events.try_recv() {
                assert!(!matches!(event.event, ControlEvent::ClientPerformRequested(_)), "a client was asked");
            }
        }
        Ok(())
    }
}

/// Runs `command` while the clients do their part, and says how it ended.
async fn meanwhile<T>(mut command: Command, clients: impl Future<Output = Result<T>>) -> Result<Output> {
    let (out, done) = tokio::join!(command.output(), timeout(Duration::from_secs(35), clients));
    let out = out?;
    done.map_err(|_| format!("the chosen client wasn't asked: {out:?}"))??;
    Ok(out)
}

/// A client attached to the pane's session.
struct Client {
    control: ControlClient,
    events: Events,
}

impl Client {
    /// Declares the client's commands, and with `words` which desktop it is
    /// of. An older client has none.
    async fn says(&self, words: Option<&str>) -> Result {
        let action = |name: &str| KeymapAction { name: name.into(), kind: Some("client".into()), args: Some(json!({"type":"object"})), ..Default::default() };
        let mut actions = Vec::from(["olo.open", "olo.targets", "olo.run", "olo.run.cancel", "olo.wait", "olo.file"].map(action));
        actions.extend(words.map(|words| KeymapAction { args: None, keywords: Some(words.into()), ..action(ENTRY) }));
        self.control.client_keymap(&actions, &[], &[]).await?;
        Ok(())
    }

    async fn asked(&mut self, action: &str) -> Result<ClientPerformRequested> {
        loop {
            let event = self.events.recv().await.ok_or("Rex disconnected")?.event;
            if let ControlEvent::ClientPerformRequested(call) = event {
                assert_eq!(call.action, action);
                return Ok(call);
            }
        }
    }

    async fn replies(&self, call: &ClientPerformRequested, answer: Value) -> Result {
        self.control.client_reply_ok(&call.call_id, answer).await?;
        Ok(())
    }

    async fn answers(&mut self, action: &str, answer: Value) -> Result<ClientPerformRequested> {
        let call = self.asked(action).await?;
        self.replies(&call, answer).await?;
        Ok(call)
    }
}

#[tokio::test]
async fn each_command_asks_the_client_that_serves_the_desktop_and_stays_with_it() -> Result {
    timeout(GUARD, async {
        let Some(host) = Host::start().await? else { return Ok(()) };
        // Neither serves yet. The last to connect is asked.
        let mut first = host.client(Some("desktop:one")).await?;
        let mut second = host.client(Some("desktop:one")).await?;
        host.asks(&mut second, None).await?;
        first.says(Some("desktop:one serving:5")).await?;
        host.asks(&mut first, None).await?;

        // The other client begins to serve while an answer is on its way.
        // The one that took the request has the rest of it: what to wait
        // for, and the file in its pieces.
        let waits = [
            vec![
                ("olo.wait", json!({"ok":true,"stdout":"/there/shot.png\n","files":[{"id":"shot","path":"/there/shot.png","size":4}]})),
                ("olo.file", json!({"ok":true,"base64":"AQI=","count":2,"done":false})),
                ("olo.file", json!({"ok":true,"base64":"AwQ=","count":2,"done":true})),
            ],
            vec![("olo.wait", json!({"ok":true,"stdout":"done\n"}))],
        ];
        for ((args, action), rest) in COMMANDS.into_iter().zip(waits) {
            let slow = async {
                let call = first.asked(action).await?;
                first.says(Some("desktop:one")).await?;
                second.says(Some("desktop:one serving:9")).await?;
                first.replies(&call, json!({"pending":"later"})).await?;
                for (action, answer) in rest {
                    first.answers(action, answer).await?;
                }
                Ok::<_, Box<dyn std::error::Error>>(())
            };
            let out = meanwhile(host.olo(args, None), slow).await?;
            assert!(out.status.success(), "{args:?}: {out:?}");
            let said = String::from_utf8(out.stdout)?;
            if action == "olo.open" {
                assert_eq!(fs::read(said.trim_end())?, [1, 2, 3, 4], "{said}");
            } else {
                assert_eq!(said, "done\n");
            }
            host.asks(&mut second, None).await?;
            std::mem::swap(&mut first, &mut second);
        }

        // Ctrl+C starts another `olo`, to cancel the run. It reaches the
        // client that has the run, which no longer serves.
        let mut run = host.olo(&["run", "--", "sleep", "60"], None).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let started = timeout(Duration::from_secs(10), first.asked("olo.run")).await??;
        first.says(Some("desktop:one")).await?;
        second.says(Some("desktop:one serving:12")).await?;
        // SAFETY: nothing has waited for the child, so its ID is still its own.
        unsafe { libc::kill(run.id().ok_or("the run ended")? as i32, libc::SIGINT) };
        let done = json!({"ok":true});
        let cancel = async { tokio::try_join!(first.answers("olo.run.cancel", done.clone()), second.answers("olo.run.cancel", done.clone())) };
        let (canceled, _) = timeout(Duration::from_secs(10), cancel).await??;
        let id = |call: &ClientPerformRequested| call.args.as_ref().and_then(|a| a["id"].as_str()).map(str::to_owned);
        assert!(id(&started).is_some() && id(&canceled) == id(&started), "{started:?} {canceled:?}");
        assert_eq!(run.wait().await?.code(), Some(130));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn no_command_chooses_between_two_desktops() -> Result {
    timeout(GUARD, async {
        let Some(host) = Host::start().await? else { return Ok(()) };
        let mut first = host.client(Some("desktop:one serving:5")).await?;
        let mut second = host.client(Some("desktop:one")).await?;
        let mut other = host.client(Some("desktop:two serving:6")).await?;
        host.refuses([&mut first, &mut second, &mut other]).await?;
        for client in [&mut first, &mut second, &mut other] {
            let id = client.control.client_id().ok_or("no client ID")?.to_owned();
            host.asks(client, Some(&id)).await?;
        }
        // Nobody can tell which desktop an older client is of.
        other.says(None).await?;
        host.refuses([&mut first, &mut second, &mut other]).await
    })
    .await?
}

/// Stands in for Rex in front of `olo.lua`, in the same file. It has the
/// clients of `OLO_TEST_CLIENTS` and answers with the one that was asked.
const MADE_UP: &str = r#"
local given, seen = rex, rex.json.decode(os.getenv("OLO_TEST_CLIENTS"))
local rex = { json = given.json, exec = given.exec, call = function(method, with)
  local clients = {}
  for i, c in ipairs(seen) do
    if method == "client.inspect" and c.client.client_id == with.client_id then return c end
    clients[i] = c.client
  end
  if method == "client.list" then return { clients = clients } end
  assert(method == "client.perform", method)
  return { result = { ok = true, stdout = with.client_id } }
end }
"#;

/// A private server lets every client in as one account, so the clients
/// here are made up. Both copies of the rule are given the same ones.
#[tokio::test]
async fn only_clients_the_server_let_in_as_one_account_are_taken_for_one_desktop() -> Result {
    timeout(GUARD, async {
        let Some(host) = Host::start().await? else { return Ok(()) };
        fs::write(host.server.dir.join("olo.lua"), [MADE_UP, &fs::read_to_string(LUA)?].concat())?;
        let peer = |uid: u64| json!({"kind":"peer","transport":"unix","uid":uid});
        let tailscale = |user: &str, tags: Value| json!({"kind":"tailscale","transport":"tcp","user_id":user,"tags":tags});
        let paired = || json!({"kind":"paired_device","transport":"tcp"});
        let same = Some("desktop:one");
        let serves = Some("desktop:one serving:5");
        for (what, clients, asked) in [
            ("one account", [(peer(1000), serves), (peer(1000), same)], Some("client:a")),
            ("another account says the same", [(peer(1000), same), (peer(1001), serves)], None),
            ("one Tailscale user", [(tailscale("you", Value::Null), serves), (tailscale("you", json!([])), same)], Some("client:a")),
            ("two Tailscale users", [(tailscale("you", Value::Null), same), (tailscale("them", Value::Null), same)], None),
            ("two tagged machines", [(tailscale("you", json!(["tag:ci"])), same), (tailscale("you", json!(["tag:ci"])), same)], None),
            ("no account to compare", [(paired(), same), (paired(), same)], None),
            // The server hasn't noticed yet that the second one is gone.
            ("both say that they serve", [(peer(1000), Some("desktop:one serving:9")), (peer(1000), serves)], Some("client:a")),
            ("one has yet to declare its actions", [(peer(1000), same), (peer(1000), None)], Some("client:a")),
        ] {
            let mut seen = Vec::new();
            for (id, (who, words)) in ["client:a", "client:b"].into_iter().zip(clients) {
                let actions = words.map(|words| json!([{"name":"olo.open"}, {"name":ENTRY,"keywords":words}]));
                let info = json!({"kind":"app","name":"Olo Rex"});
                seen.push(json!({"client":{"client_id":id,"connection_state":"connected","info":info,"principal":who,"session_ids":[host.session]},"actions":actions}));
            }
            let listed: Vec<_> = seen.iter().map(|c| &c["client"]).collect();
            let list = json!({"clients":listed});
            assert_eq!(desktop::attached(&list, Some(&host.session), None), ["client:a", "client:b"]);
            assert_eq!(desktop::choose(&seen), asked, "{what}: olo agent and olo-op");

            let out = host.olo(&["open", "https://example.com"], None).env_remove("REX_BLOCK").env("OLO_TEST_CLIENTS", json!(seen).to_string()).output().await?;
            match asked {
                Some(id) => assert!(out.status.success() && out.stdout == id.as_bytes(), "{what}: {out:?}"),
                None => assert!(out.status.code() == Some(69) && String::from_utf8_lossy(&out.stderr).contains(SEVERAL), "{what}: {out:?}"),
            }
        }
        Ok(())
    })
    .await?
}
