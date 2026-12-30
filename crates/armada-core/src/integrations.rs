//! Each project sees its selected entries and every global entry.
//! Only the client starting a server needs a binding's value.
use super::{ArmadaEngine, StoredAgent};
use crate::db::DbError;
use crate::vault_store::{FieldUse, VaultAccess};
use olo_armada_proto::{CallerContext, CliKind, ResponseData, integrations::*, new_id, now_ms};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
};
use zeroize::Zeroizing;

#[path = "mcp_launch.rs"]
mod launch;
#[path = "mcp_login.rs"]
mod login;
#[path = "managed_skills.rs"]
mod skills;
#[path = "mcp_transport.rs"]
mod transport;

type Error = (String, String);
type Result<T> = std::result::Result<T, Error>;
type Reply = Result<ResponseData>;

#[derive(Default)]
pub(super) struct Changes {
    servers: Mutex<()>,
    pub(super) files: Mutex<SkillFiles>,
    logins: login::Flows,
}

#[derive(Default)]
pub(super) struct SkillFiles {
    /// A start looks again if another made a folder while it was looking.
    folders: u64,
    /// An import or a start checks for changes after reading a remote folder.
    revision: u64,
    links: BTreeMap<(u64, u64), Weak<Mutex<()>>>,
}

impl SkillFiles {
    /// Only starts writing the same directory need to wait for each other.
    fn linking(&mut self, folder: (u64, u64)) -> Arc<Mutex<()>> {
        if let Some(lock) = self.links.get(&folder).and_then(Weak::upgrade) {
            return lock;
        }
        self.links.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(Mutex::new(()));
        self.links.insert(folder, Arc::downgrade(&lock));
        lock
    }
}

fn error(why: &str) -> Error {
    ("integration".into(), why.into())
}
/// Why a start of Antigravity's is refused where its MCP servers, or the settings that trust
/// their folder, can't be written: it would start without them and say nothing.
pub(super) fn agy_settings_unwritten() -> Error {
    ("start_failed".into(), "Armada couldn’t write this run’s Antigravity settings, so Antigravity wouldn’t load its MCP servers.".into())
}
fn db(e: DbError) -> Error {
    e.refusal()
}
fn project(tree: &str, scope: Scope) -> &str {
    if scope == Scope::Host { "" } else { tree }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn oauth(t: &Transport) -> bool {
    matches!(t, Transport::Http { auth: Auth::OAuth, .. })
}

fn validate(t: &Transport) -> Result<()> {
    match t {
        Transport::Http { url, auth } => {
            let u = url::Url::parse(url).map_err(|_| error("Give an HTTPS server URL."))?;
            let local = matches!(u.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback()) || matches!(u.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback());
            if url.len() > 2048
                || !u.has_host()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.query().is_some()
                || u.fragment().is_some()
                || !(u.scheme() == "https" || local && u.scheme() == "http")
                || url.contains(['\r', '\n', '$', '\\'])
            {
                return Err(error("Use HTTPS without credentials, a query or a fragment. Only loopback accepts HTTP."));
            }
            if let Auth::VaultHeader { header, .. } = auth
                && (!valid_name(header)
                    || matches!(
                        header.to_ascii_lowercase().as_str(),
                        "host" | "content-length" | "connection" | "transfer-encoding" | "proxy-authorization" | "mcp-session-id" | "content-type" | "accept"
                    ))
            {
                return Err(error("Choose an authentication header."));
            }
        }
        Transport::Stdio { command, args, env_bindings } => {
            if command.trim().is_empty()
                || command.len() > 4096
                || command.contains(['\0', '\n', '\r'])
                || args.len() > 128
                || args.iter().any(|v| v.len() > 4096 || v.contains('\0'))
                || env_bindings.len() > 32
            {
                return Err(error("Give an executable and separate arguments."));
            }
            for key in env_bindings.keys() {
                if crate::harness::env_name_refused(key).is_some() || key.starts_with("LD_") || key.starts_with("OLO_") || matches!(key.as_str(), "PATH" | "HOME" | "TMPDIR") {
                    return Err(error("Choose a server variable, such as API_KEY."));
                }
            }
        }
    }
    Ok(())
}

type Secrets = BTreeMap<String, Zeroizing<String>>;

impl ArmadaEngine {
    fn placement(&self, owner: &str, selection: Option<Selection>) -> Result<(Scope, Vec<String>)> {
        let mut ids = match selection {
            Some(Selection::Global) => return Ok((Scope::Host, vec![])),
            Some(Selection::Projects(ids)) => ids,
            None if owner.is_empty() => return Ok((Scope::Host, vec![])),
            None => vec![owner.into()],
        };
        ids.sort();
        ids.dedup();
        if ids.is_empty() || ids.iter().any(|id| id.trim().is_empty()) {
            return Err(error("Choose at least one project."));
        }
        for id in &ids {
            self.db.get_tree(id).map_err(db)?;
        }
        Ok((Scope::Project, ids))
    }

    fn bindings(&self, tree: &str, row: &Server, actor: &str) -> Result<Secrets> {
        let mut values = BTreeMap::new();
        let mut read = |key: &str, b: &Binding| -> Result<()> {
            let unavailable = || error("This server needs a shared field in this project’s Vault.");
            let (item, field) = if b.by_project.is_empty() && row.projects.len() == 1 {
                (&b.item_id, &b.field)
            } else {
                if b.by_project.keys().ne(row.projects.iter()) {
                    return Err(unavailable());
                }
                let (item, field) = b.by_project.get(tree).ok_or_else(unavailable)?;
                (item, field)
            };
            if row.scope != Scope::Project || !row.projects.iter().any(|p| p == tree) || field.trim().is_empty() || item.trim().is_empty() {
                return Err(unavailable());
            }
            let access = VaultAccess { agent: true, reported_actor: actor.into() };
            let mut detail = self.read_vault(tree, item, Some(field), &access, FieldUse::Read).map_err(|_| unavailable())?;
            let field = detail.fields.iter_mut().find(|f| f.key == *field).ok_or_else(unavailable)?;
            let value = Zeroizing::new(std::mem::take(&mut field.value));
            if detail.item.tree_id != tree
                || !detail.item.share.allows(now_ms())
                || value.is_empty()
                || value.contains('\0')
                || matches!(row.transport, Transport::Http { .. }) && !value.bytes().all(|c| (32..=126).contains(&c))
            {
                return Err(unavailable());
            }
            values.insert(key.to_owned(), value);
            Ok(())
        };
        match &row.transport {
            Transport::Stdio { env_bindings, .. } => {
                for (key, b) in env_bindings {
                    read(key, b)?;
                }
            }
            Transport::Http { auth: Auth::VaultHeader { header, binding }, .. } => read(header, binding)?,
            _ => {}
        }
        Ok(values)
    }

    fn servers(&self, owner: &str) -> Result<Vec<Server>> {
        self.db.integrations(owner, "mcp").map_err(db)
    }

    fn projects_for(&self, tree: &str, scope: Scope) -> Result<Vec<String>> {
        if scope == Scope::Host { Ok(self.db.list_trees().map_err(db)?.into_iter().map(|t| t.tree_id).collect()) } else { Ok(vec![tree.to_owned()]) }
    }

    pub(super) fn mcp(&self, caller: &CallerContext, tree: &str, scope: Scope, change: Mcp, selection: Option<Selection>) -> Reply {
        if scope == Scope::Project && tree.trim().is_empty() {
            return Err(error("Give the project name."));
        }
        let cwd = match scope {
            Scope::Project => self.db.get_tree(tree).map_err(db)?.root_cwd.into(),
            Scope::Host => self.home_dir.clone(),
        };
        let owner = project(tree, scope);
        let agent = self.resolve_caller_agent(caller)?;
        let list = |mut managed: Vec<Server>| {
            if agent.is_some() {
                managed.retain(|m| m.projects.len() == 1);
            }
            for server in &mut managed {
                if server.tested_project.as_ref().is_some_and(|id| id != tree) {
                    server.status = Status::Untested;
                    server.tested_at = None;
                    server.tested_project = None;
                }
            }
            Ok(ResponseData::McpServers(Servers {
                managed,
                support: BTreeMap::from([
                    ("claude".into(), Support::Managed { browser_sign_in: false }),
                    ("codex".into(), Support::Managed { browser_sign_in: self.agy_auth.find_cli_binary(CliKind::Codex).is_some() }),
                    ("agy".into(), Support::Managed { browser_sign_in: false }),
                    ("pi".into(), Support::Managed { browser_sign_in: false }),
                ]),
                antigravity_read_only: if scope == Scope::Host { crate::harness::antigravity_account_servers(&self.home_dir) } else { vec![] },
                affected_projects: self.projects_for(tree, scope)?,
            }))
        };
        let name = match &change {
            Mcp::List => return list(self.servers(owner)?),
            Mcp::Add { name, .. }
            | Mcp::Edit { name, .. }
            | Mcp::Remove { name }
            | Mcp::Enable { name, .. }
            | Mcp::Disable { name, .. }
            | Mcp::Show { name }
            | Mcp::Test { name }
            | Mcp::Cancel { name }
            | Mcp::SignIn { name, .. }
            | Mcp::Finish { name, .. } => name.clone(),
        };
        if !valid_name(&name) {
            return Err(error("Give a short server name with letters, digits, hyphens or underscores."));
        }
        let no_program = || error("Choose Claude Code, Codex, Antigravity or Pi.");
        if let Mcp::Add { harnesses, .. } | Mcp::Edit { harnesses, .. } | Mcp::Enable { harnesses, .. } | Mcp::Disable { harnesses, .. } = &change
            && harnesses.contains(&CliKind::Command)
        {
            return Err(no_program());
        }
        let get = || -> Result<Option<Server>> { Ok(self.servers(owner)?.into_iter().find(|s| s.name == name)) };
        let prior: Option<Server> = get()?;
        if prior.as_ref().is_some_and(|s| s.projects.len() > 1) && (agent.is_some() || (selection.is_none() && !matches!(change, Mcp::Show { .. } | Mcp::Test { .. }))) {
            return Err(error("Select the projects for this shared entry."));
        }
        let mut row = match &change {
            Mcp::Add { transport, harnesses, .. } if prior.is_none() => {
                validate(transport)?;
                Server {
                    id: new_id(),
                    name: name.clone(),
                    scope,
                    projects: vec![],
                    revision: new_id(),
                    transport: transport.clone(),
                    harnesses: harnesses.clone(),
                    status: Status::Untested,
                    tested_at: None,
                    tested_project: None,
                }
            }
            Mcp::Add { .. } => return Err(error("That name is already in use in this scope.")),
            _ => prior.clone().ok_or_else(|| error("There is no managed server with that name in this scope."))?,
        };
        if matches!(change, Mcp::Add { .. } | Mcp::Edit { .. }) {
            (row.scope, row.projects) = self.placement(owner, selection)?;
        } else if selection.is_some() && self.placement(owner, selection)? != (row.scope, row.projects.clone()) {
            return Err(error("The server changed. Read it again."));
        }
        let actor = agent.as_ref().map(|a| a.manifest.handle.clone()).unwrap_or_else(|| "a person".into());
        let mut remove = false;
        match change {
            Mcp::List => unreachable!(),
            Mcp::Show { .. } => return list(vec![row]),
            Mcp::Remove { .. } => remove = true,
            Mcp::Test { .. } => {
                if oauth(&row.transport) {
                    return Err(error("Test this OAuth server from its signed-in client."));
                }
                let secrets = self.bindings(tree, &row, &actor)?;
                row.status = transport::test(&row, &secrets, &cwd);
                row.tested_at = Some(now_ms());
                row.tested_project = (row.projects.len() > 1).then(|| tree.to_owned());
            }
            Mcp::SignIn { harness, .. } => {
                if !oauth(&row.transport) || harness != CliKind::Codex || !row.harnesses.contains(&harness) {
                    return Err(error("Sign-in here requires an enabled Codex OAuth server."));
                }
                let bin = self.agy_auth.find_cli_binary(harness).ok_or_else(|| error("Codex is not installed."))?;
                return self.integrations.logins.begin(caller, &row, &self.home_dir, &bin, || Ok(get()?.is_some_and(|s| s.revision == row.revision)));
            }
            Mcp::Cancel { .. } => return self.integrations.logins.cancel(caller, &row),
            Mcp::Finish { callback, .. } => {
                self.integrations.logins.finish(caller, &row, callback)?;
                row.status = Status::SignedIn { harness: CliKind::Codex };
            }
            action => {
                let disable = matches!(action, Mcp::Disable { .. });
                let allow_off = disable || matches!(action, Mcp::Edit { .. });
                match action {
                    Mcp::Edit { transport, harnesses, .. } => {
                        validate(&transport)?;
                        row.transport = transport;
                        // An older app shows only Claude Code and Codex. Its edit keeps the
                        // programs it couldn't show.
                        let older = caller.wire.is_some_and(|level| level < olo_armada_proto::MCP_PROGRAMS_WIRE);
                        let kept: Vec<CliKind> = row.harnesses.iter().copied().filter(|c| older && matches!(c, CliKind::Antigravity | CliKind::Pi) && !harnesses.contains(c)).collect();
                        row.harnesses = harnesses;
                        row.harnesses.extend(kept);
                    }
                    Mcp::Enable { harnesses, .. } | Mcp::Disable { harnesses, .. } => {
                        if harnesses.is_empty() {
                            return Err(error("Name the programs to change."));
                        }
                        for cli in harnesses {
                            row.harnesses.retain(|c| *c != cli);
                            if !disable {
                                row.harnesses.push(cli);
                            }
                        }
                    }
                    Mcp::Add { .. } => {}
                    _ => unreachable!(),
                }
                if !allow_off && row.harnesses.is_empty() {
                    return Err(no_program());
                }
                if !disable {
                    for id in row.projects.iter().map(String::as_str).chain(row.projects.is_empty().then_some("")) {
                        self.bindings(id, &row, &actor)?;
                    }
                }
                row.revision = new_id();
                row.tested_at = None;
                row.tested_project = None;
                row.status = if oauth(&row.transport) { Status::NeedsSignIn } else { Status::Untested };
            }
        }
        // Don't let a delayed test or login overwrite a newer edit.
        let _guard = self.integrations.servers.lock().unwrap();
        if get()?.as_ref().map(|s| &s.revision) != prior.as_ref().map(|s| &s.revision) {
            return Err(error("The server changed. Read it again."));
        }
        self.db.save_integration(&row.id, &row.projects, "mcp", &name, (!remove).then_some(&row)).map_err(db)?;
        if let Some(old) = prior
            && (remove || old.revision != row.revision)
        {
            self.integrations.logins.invalidate(&old.revision);
        }
        let _ = self.db.record_audit(caller.user.as_ref(), "mcp", &row.id, serde_json::json!({"tree":tree,"actor":actor,"removed":remove}));
        if remove { Ok(ResponseData::Ok) } else { list(vec![row]) }
    }
}

/// The run's own settings of Antigravity's, in the run's folder.
pub(super) const AGY_SETTINGS: &str = "agy-settings.json";

/// Where a start's managed servers go: the run's own socket (the relay's) and the run's own
/// folder.
pub(super) struct Launch<'a> {
    pub socket: &'a Path,
    pub run: &'a Path,
}

#[cfg(test)]
impl<'a> Launch<'a> {
    /// A start whose socket and run folder are both `path`.
    pub(super) fn only(path: &'a Path) -> Self {
        Self { socket: path, run: path }
    }
}

// OAuth grants belong to this configuration, including its URL. Never
// reuse the account's entry for a server with the same display name.
fn alias(row: &Server) -> String {
    format!("olo_{}_{}", row.name.chars().take(24).collect::<String>(), row.revision.replace('-', ""))
}

fn codex_value(value: &serde_json::Value) -> Result<String> {
    let table = toml::Table::try_from(value).map_err(|_| error("Invalid MCP settings."))?;
    let pairs = table.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>();
    Ok(format!("{{{}}}", pairs.join(",")))
}

impl ArmadaEngine {
    /// This start's managed servers, each harness its own way: Claude Code's and Codex's by
    /// their flags, Antigravity's by a plugin and Pi's by an extension in the run's folder.
    /// Where Antigravity got servers, the folder its plugin is in, for its run to trust.
    pub(super) fn managed_servers(&self, agent: &StoredAgent, place: &Launch, argv: &mut Vec<String>) -> Result<Option<String>> {
        let cli = agent.manifest.cli;
        if cli == CliKind::Command {
            return Ok(None);
        }
        let tree = &agent.manifest.tree_id;
        let mut configs = serde_json::Map::new();
        // (A fork gets none.)
        let rows = if agent.lineage.is_fork || agent.lineage.read_only_fork { vec![] } else { self.servers("")?.into_iter().chain(self.servers(tree)?).collect() };
        for row in rows {
            if !row.harnesses.contains(&cli) {
                continue;
            }
            self.bindings(tree, &row, &agent.manifest.handle).map_err(|(code, why)| (code, format!("MCP server “{}” cannot start. {why}", row.name)))?;
            let config = match &row.transport {
                Transport::Http { url, auth: Auth::None | Auth::OAuth } => {
                    if cli == CliKind::Claude {
                        serde_json::json!({"type":"http","url":url})
                    } else {
                        serde_json::json!({"url":url})
                    }
                }
                _ => {
                    // (Its paths go in the program's own settings, as text.)
                    let relay = || error("The MCP relay is unavailable.");
                    let program = self.agent_init.lock().unwrap().clone().ok_or_else(relay)?;
                    serde_json::json!({"command":program.to_str().ok_or_else(relay)?,"args":["mcp-pipe",place.socket.to_str().ok_or_else(relay)?,row.revision]})
                }
            };
            configs.insert(alias(&row), config);
        }
        match cli {
            CliKind::Antigravity => return launch::antigravity(place.run, &agent.manifest.flags, configs, argv),
            CliKind::Pi => return launch::pi(place.run, configs, argv).map(|()| None),
            _ if configs.is_empty() => return Ok(None),
            _ => {}
        }
        let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
        let collision = || error("Remove the custom MCP override before using managed servers.");
        if cli == CliKind::Claude {
            let placeholder = r#"--mcp-config={"mcpServers":{}}"#;
            let arg = format!("--mcp-config={}", serde_json::json!({"mcpServers":configs}));
            if argv[..at].iter().any(|a| a.starts_with("--mcp-config") && a != placeholder) {
                return Err(collision());
            }
            if let Some(slot) = argv[..at].iter_mut().find(|a| *a == placeholder) {
                *slot = arg;
            } else {
                argv.insert(at, arg);
            }
        } else {
            // A second override replaces the entire first table, including
            // every account server that codex_settings explicitly disabled.
            if agent.manifest.flags.iter().any(|a| a.contains("mcp_servers")) {
                return Err(collision());
            }
            let mut entries = Vec::new();
            for (name, config) in configs {
                entries.push(format!("{name}={}", codex_value(&config)?));
            }
            if let Some(table) = argv[..at].iter_mut().find(|s| s.starts_with("mcp_servers={")) {
                let off = table.strip_suffix('}').ok_or_else(collision)?;
                let separator = if off.ends_with('{') { "" } else { "," };
                *table = format!("{off}{separator}{}}}", entries.join(","));
            } else {
                argv.splice(at..at, ["-c".to_string(), format!("mcp_servers={{{}}}", entries.join(","))]);
            }
        }
        Ok(None)
    }

    /// A child opened the run socket. Look up its program by revision
    /// under the stamped principal, never by a project supplied on stdin.
    pub(crate) fn mcp_pipe(&self, caller: CallerContext, revision: &str, reader: std::io::BufReader<std::os::unix::net::UnixStream>, out: std::os::unix::net::UnixStream) -> Result<()> {
        let refuse = || error("The MCP server is unavailable.");
        let current = || {
            let super::access::Who::Agent(agent) = self.who(&caller)? else { return Err(refuse()) };
            if agent.lineage.is_fork || agent.lineage.read_only_fork {
                return Err(refuse());
            }
            let tree = &agent.manifest.tree_id;
            let row = self.servers("")?.into_iter().chain(self.servers(tree)?).find(|s| s.revision == revision && s.harnesses.contains(&agent.manifest.cli)).ok_or_else(refuse)?;
            Ok((agent.manifest, row))
        };
        let (agent, row) = current()?;
        if matches!(row.transport, Transport::Http { auth: Auth::None | Auth::OAuth, .. }) {
            return Err(refuse());
        }
        let bindings = || {
            let (now, server) = current()?;
            if now.tree_id != agent.tree_id || now.cli != agent.cli {
                return Err(refuse());
            }
            let values = self.bindings(&now.tree_id, &server, &now.handle)?;
            self.who(&caller)?;
            Ok(values)
        };
        transport::relay(&row, bindings, Path::new(&agent.cwd), reader, out).map_err(|_| refuse())
    }
}
