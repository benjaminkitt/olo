//! The file picker keeps paths in the local profile. A relay can serve
//! several machines and each one can have more than one account.
use super::{Pane, clean};
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_RECENTS: usize = 16;
const MAX_HISTORY: usize = 128;
const MAX_BYTES: u64 = 1 << 20;
const LIFETIME: u64 = 30 * 24 * 60 * 60;
const FAILURE: &str = "Couldn’t update recent paths.";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Scope {
    host: String,
    machine: String,
    account: String,
}

#[derive(Serialize, Deserialize)]
struct Visit {
    scope: Scope,
    path: String,
    file: bool,
    used: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Visit(Visit),
    Folder((String, String, String)),
}

impl Saved {
    fn visit(self, modified: u64) -> Option<Visit> {
        match self {
            Self::Visit(v) => Some(v),
            Self::Folder((host, identity, path)) => {
                // An old entry recorded only the folder. Use the last write
                // as its upper age bound, without refreshing it on every save.
                let (machine, account) = identity.split_once(':').unwrap_or(("", &identity));
                if account.is_empty() || account.contains(':') {
                    return None;
                }
                let scope = Scope { host, machine: machine.into(), account: account.into() };
                Some(Visit { scope, path, file: false, used: modified })
            }
        }
    }
}

pub(super) enum Edit {
    List,
    Remember(String, bool),
    Forget(String),
}

fn valid(path: &str) -> bool {
    path.len() <= 4096 && path.starts_with('/') && clean(path) && !path.split('/').any(|s| matches!(s, "." | ".."))
}

fn update(history: &mut Vec<Visit>, scope: &Scope, edit: Edit, now: u64) {
    history.retain(|v| {
        valid(&v.path)
            && v.used <= now
            && now - v.used < LIFETIME
            && (v.scope != *scope
                || match &edit {
                    Edit::List => true,
                    Edit::Remember(path, _) | Edit::Forget(path) => v.path != *path,
                })
    });
    if let Edit::Remember(path, file) = edit
        && valid(&path)
    {
        history.insert(0, Visit { scope: scope.clone(), path, file, used: now });
    }
    history.truncate(MAX_HISTORY);
}

fn recent_paths(scope: Scope, edit: Edit) -> Result<Vec<(String, bool)>, String> {
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Some(profile) = crate::alternate::profile() else { return Ok(Vec::new()) };
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if !crate::settings::otalk::current().recent_paths() {
        return Ok(Vec::new());
    }
    let file = profile.join("recent-directories.json");
    let mut history = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&file) {
        Ok(f) => {
            let meta = f.metadata().map_err(|_| FAILURE)?;
            if !meta.is_file() || meta.len() > MAX_BYTES {
                return Err(FAILURE.into());
            }
            let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default().as_secs();
            let rows: Vec<Saved> = serde_json::from_reader(f.take(MAX_BYTES)).map_err(|_| FAILURE)?;
            rows.into_iter().filter_map(|row| row.visit(modified)).collect()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        _ => return Err(FAILURE.into()),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| FAILURE)?.as_secs();
    let write = !matches!(edit, Edit::List);
    update(&mut history, &scope, edit, now);
    if write && crate::settings::otalk::current().recent_paths() {
        let bytes = serde_json::to_vec(&history).map_err(|_| FAILURE)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(FAILURE.into());
        }
        olo_kit::store::write_private(&file, &bytes).map_err(|_| FAILURE)?;
    }
    Ok(history.into_iter().filter(|v| v.scope == scope).take(MAX_RECENTS).map(|v| (v.path, v.file)).collect())
}

impl Pane {
    pub(super) async fn recent(&self, edit: Edit) -> Result<Vec<(String, bool)>, String> {
        if !crate::settings::otalk::current().recent_paths() || !self.on_server && self.info.host_id.is_empty() {
            return Ok(Vec::new());
        }
        let auth = self.ctrl.capabilities();
        let Some(account) = auth.account().filter(|s| !s.is_empty()) else { return Ok(Vec::new()) };
        let machine = if self.info.host_id.is_empty() { auth.host_id().unwrap_or_default() } else { self.info.host_id.clone() };
        if machine.is_empty() && !self.local {
            return Ok(Vec::new());
        }
        let scope = Scope { host: self.key.host_key.clone(), machine, account };
        self.check()?;
        tokio::task::spawn_blocking(move || recent_paths(scope, edit)).await.map_err(|_| FAILURE)?
    }

    pub(crate) async fn forget_recent(&self, path: String) -> Result<Vec<(String, bool)>, String> {
        self.check()?;
        self.recent(Edit::Forget(path)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_file_can_be_forgotten_without_touching_another_host_or_account() {
        let a = Scope { host: "work".into(), machine: "one".into(), account: "ann".into() };
        let b = Scope { account: "bob".into(), ..a.clone() };
        let c = Scope { machine: "two".into(), ..a.clone() };
        let d = Scope { host: "home".into(), ..a.clone() };
        let mut rows = Vec::new();
        for scope in [&a, &b, &c, &d, &a] {
            update(&mut rows, scope, Edit::Remember("/x".into(), true), 20);
        }
        assert_eq!(rows.len(), 4);
        assert!(rows[0].file && rows[0].scope == a);
        update(&mut rows, &a, Edit::Forget("/x".into()), 21);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|v| v.scope != a));
        update(&mut rows, &a, Edit::List, 20 + LIFETIME);
        assert!(rows.is_empty());
    }

    #[test]
    fn revisiting_a_path_at_capacity_preserves_other_accounts_until_a_new_visit() {
        let a = Scope { host: "work".into(), machine: "one".into(), account: "ann".into() };
        let b = Scope { account: "bob".into(), ..a.clone() };
        let mut rows = Vec::new();
        for n in 0..MAX_HISTORY {
            let scope = if n % 2 == 0 { &a } else { &b };
            update(&mut rows, scope, Edit::Remember(format!("/reports/{n}"), false), 10);
        }
        assert_eq!(rows.len(), 128);
        update(&mut rows, &a, Edit::Remember("/reports/0".into(), true), 11);
        assert_eq!(rows.len(), MAX_HISTORY);
        assert!(rows[0].scope == a && rows[0].file && rows[0].path == "/reports/0");
        assert_eq!(rows.last().unwrap().path, "/reports/1");

        let bytes = serde_json::to_vec(&rows).unwrap();
        let saved: Vec<Saved> = serde_json::from_slice(&bytes).unwrap();
        let mut rows: Vec<_> = saved.into_iter().filter_map(|row| row.visit(12)).collect();
        update(&mut rows, &b, Edit::Remember("/reports/0".into(), false), 12);
        assert_eq!(rows.len(), MAX_HISTORY);
        assert!(rows[0].scope == b && !rows[0].file && rows[0].path == "/reports/0");
        assert!(rows[1].scope == a && rows[1].file && rows[1].path == "/reports/0");
        assert!(rows.iter().all(|row| row.path != "/reports/1"));
        assert_eq!(rows.last().unwrap().path, "/reports/2");
    }

    #[test]
    fn a_missing_account_cannot_record_or_read_paths_in_a_private_profile() {
        use crate::hub::RexHub;
        use crate::settings::otalk;
        use serde_json::json;

        let home = crate::test_dir::new("rex-history-");
        let name = "hub::files::paths::history::tests::a_missing_account_cannot_record_or_read_paths_in_a_private_profile";
        if olo_kit::lint::own_program_with(name, |cmd| {
            cmd.env_clear().env("OLO_HEADLESS", "1");
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                cmd.env("LD_LIBRARY_PATH", path);
            }
            for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                cmd.env(key, home.path());
            }
        })
        .is_some()
        {
            return;
        }
        let root = home.path().join("profile");
        let _profile = crate::HostedRex::prepare(&root).unwrap();
        otalk::update(|model| model.apply("client.setting.terminal.path_browser.recent_paths", &json!({"value":true}))).unwrap();
        let file = root.join("recent-directories.json");
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            for account in [None, Some("ann"), Some("bob"), Some(""), Some("ann"), None] {
                let (ctrl, mut peer) = hub.test_requests().await;
                let key = super::super::super::tests::install(&hub, ctrl.clone());
                let reply = async {
                    let (req, send) = peer.recv().await.unwrap();
                    assert_eq!(req["method"], "server.whoami");
                    send.send(json!({"principal":{"kind":"local","transport":"unix","display":"Private"},"account":account})).unwrap();
                };
                let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(3), async { tokio::join!(ctrl.call_raw("server.whoami", None), reply) }).await.unwrap();
                result.unwrap();
                assert_eq!(ctrl.capabilities().account().as_deref(), account);
                {
                    let mut state = hub.state.lock().unwrap();
                    let host = state.hosts.get_mut("work").unwrap();
                    host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[0].host_id = "same-machine".into();
                }
                let pane = hub.file_pane(&key).unwrap();
                let before = std::fs::read(&file).ok();
                let prior = pane.recent(Edit::List).await.unwrap();
                if let Some(id) = account.filter(|id| !id.is_empty()) {
                    let path = format!("/home/{id}/Reports");
                    if id == "ann" && before.is_some() {
                        assert_eq!(prior, [(path.clone(), false)]);
                    } else {
                        assert!(prior.is_empty());
                    }
                    assert_eq!(pane.recent(Edit::Remember(path.clone(), false)).await.unwrap(), [(path, false)]);
                } else {
                    assert!(prior.is_empty());
                    assert!(pane.recent(Edit::Remember("/private".into(), false)).await.unwrap().is_empty());
                    assert_eq!(std::fs::read(&file).ok(), before);
                }
            }
        });
        let visits: Vec<Visit> = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(visits.iter().map(|v| v.scope.account.as_str()).collect::<Vec<_>>(), ["ann", "bob"]);
    }

    #[test]
    fn old_folders_age_from_their_last_write_and_hidden_characters_do_not_reach_the_picker() {
        let saved: Saved = serde_json::from_str(r#"["team","host:ann","/work"]"#).unwrap();
        let mut rows = vec![saved.visit(12).unwrap()];
        let scope = rows[0].scope.clone();
        assert_eq!(scope.machine, "host");
        assert_eq!(scope.account, "ann");
        assert!(!rows[0].file);
        for path in ["/work/../temp", "/work\u{85}log", "relative"] {
            update(&mut rows, &scope, Edit::Remember(path.into(), true), 13);
        }
        assert_eq!(rows.len(), 1);
        let saved: Vec<Saved> = serde_json::from_slice(&serde_json::to_vec(&rows).unwrap()).unwrap();
        let mut rows = vec![saved.into_iter().next().unwrap().visit(999).unwrap()];
        update(&mut rows, &scope, Edit::List, 12 + LIFETIME);
        assert!(rows.is_empty());
    }
}
