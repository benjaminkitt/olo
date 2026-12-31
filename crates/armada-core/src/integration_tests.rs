type BeforeSkillList = Box<dyn Fn(&std::path::Path)>;

thread_local! {
    pub(super) static BEFORE_SKILL_LIST: std::cell::RefCell<Option<BeforeSkillList>> = const { std::cell::RefCell::new(None) };
}

mod managed_integration_tests {
    use super::*;
    use crate::engine::integrations::Launch;
    use olo_armada_proto::integrations::*;
    use std::{
        fs,
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        os::unix::{
            ffi::OsStrExt,
            fs::{PermissionsExt, symlink},
        },
        path::Path,
    };

    /// A folder whose path a program's settings can name, and a stand-in's list of its
    /// arguments, one a line: `/var/tmp`'s where the tests' own folder isn't UTF-8 or has a
    /// line break in its path.
    fn utf8_dir() -> TestDir {
        let odd = super::super::scratch::root().to_str().is_none_or(|path| path.contains(['\n', '\r']));
        TestDir::make("", "olo-mcp-", 81 - "/run/olo-armada".len(), odd.then(|| "/var/tmp".into()))
    }

    fn request(change: Mcp) -> Request {
        Request::Mcp { tree_id: "website".into(), scope: Scope::Project, change }
    }

    fn add(name: &str, transport: Transport) -> Mcp {
        Mcp::Add { name: name.into(), transport, harnesses: vec![CliKind::Claude, CliKind::Codex] }
    }

    #[test]
    fn editing_a_disabled_server_keeps_it_out_of_launches() {
        let (eng, dir) = two_projects();
        let send = |change| ask(&eng, &CallerContext::operator(), request(change));
        let name = "issues".to_owned();
        let http = |url: &str| Transport::Http { url: url.into(), auth: Auth::None };
        let old = http("https://old.example/mcp");
        assert!(!send(Mcp::Add { name: name.clone(), transport: old.clone(), harnesses: vec![] }).ok);
        assert!(send(add(&name, old)).ok);
        assert!(send(Mcp::Disable { name: name.clone(), harnesses: vec![CliKind::Claude, CliKind::Codex] }).ok);
        let url = "https://new.example/mcp";
        let reply = send(Mcp::Edit { name: name.clone(), transport: http(url), harnesses: vec![] });
        assert!(reply.ok, "{:?}", reply.error);
        let Some(ResponseData::McpServers(rows)) = send(Mcp::Show { name }).data else { panic!() };
        assert!(matches!(&rows.managed[0].transport, Transport::Http { url: saved, .. } if saved == url));
        assert!(rows.managed[0].harnesses.is_empty());
        let mut args = vec!["codex".into()];
        eng.managed_servers(&eng.db.get_agent("website", "qa").unwrap(), &Launch::only(&dir.join("unused")), &mut args).unwrap();
        assert_eq!(args, ["codex"]);
    }

    #[test]
    fn project_configs_keep_unrelated_account_servers_off_and_their_grants_separate() {
        let (eng, dir) = two_projects_in(utf8_dir());
        let cli = CallerContext::operator();
        let url = "https://issues.example/mcp";
        let server = || Transport::Http { url: url.into(), auth: Auth::OAuth };
        for name in ["linear", "second"] {
            let reply = ask(&eng, &cli, request(add(name, server())));
            let Some(ResponseData::McpServers(rows)) = reply.data else { panic!("{:?}", reply.error) };
            assert!(matches!(rows.managed[0].status, Status::NeedsSignIn));
        }
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Codex);
        let account = dir.join("isolated");
        fs::create_dir(&account).unwrap();
        let previous = "[mcp_servers.linear]\ncommand='ignored'\n[mcp_servers.'unrelated.xyz']\ncommand='ignored'\n";
        fs::write(account.join("config.toml"), previous).unwrap();
        for name in ["linear", "second"] {
            let req = Request::Mcp { tree_id: "site".into(), scope: Scope::Project, change: add(name, server()) };
            assert!(ask(&eng, &cli, req).ok);
        }
        let source = dir.join("sample");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        let notes = Request::Skill {
            tree_id: String::new(),
            scope: Scope::Host,
            change: Skill::Import { name: "notes".into(), source: source.display().to_string(), harnesses: vec![CliKind::Claude, CliKind::Codex], preview: false },
        };
        assert!(ask(&eng, &cli, notes).ok);
        let argv = started_argv(&eng, "cc", CliKind::Claude, &work, |_| {});
        let flags = started_argv(&eng, "cx", CliKind::Codex, &work, |m| {
            m.env.insert("CODEX_HOME".into(), account.display().to_string());
        });
        for handle in ["cc", "cx"] {
            assert!(ask(&eng, &cli, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false }).ok);
        }
        assert_eq!(fs::read_to_string(account.join("config.toml")).unwrap(), previous);
        let plugin = argv.windows(2).find(|a| a[0] == "--plugin-dir").unwrap();
        assert!(PathBuf::from(&plugin[1]).join("skills/notes/SKILL.md").exists());
        let links = fs::read_dir(account.join("skills/olo-armada-managed")).unwrap();
        assert!(links.into_iter().any(|e| e.unwrap().path().join("SKILL.md").is_file()));
        assert!(argv.iter().any(|a| a == "--strict-mcp-config"));
        let cfg = argv.iter().find_map(|s| s.strip_prefix("--mcp-config=")).unwrap();
        let table: serde_json::Value = serde_json::from_str(cfg).unwrap();
        assert_eq!(table["mcpServers"].as_object().unwrap().len(), 2);
        let tables: Vec<_> = flags.iter().filter(|s| s.starts_with("mcp_servers=")).collect();
        assert_eq!(tables.len(), 1);
        let parsed: toml::Table = tables[0].parse().unwrap();
        let servers = parsed["mcp_servers"].as_table().unwrap();
        assert_eq!(servers.len(), 4);
        for name in ["linear", "unrelated.xyz"] {
            assert_eq!(servers[name]["enabled"].as_bool(), Some(false));
        }
        assert_eq!(servers.values().filter(|t| t.get("url").and_then(toml::Value::as_str) == Some(url)).count(), 2);
        assert!(flags.contains(&"features.apps=false".to_owned()) && flags.contains(&"features.plugins=false".to_owned()));
        let launch = |tree, handle, args: &mut Vec<String>| eng.managed_servers(&eng.db.get_agent(tree, handle).unwrap(), &Launch::only(&dir.join("unused")), args).unwrap();
        let mut empty = vec!["codex".into(), "-c".into(), "mcp_servers={}".into()];
        launch("website", "qa", &mut empty);
        let table: toml::Table = empty[2].parse().unwrap();
        assert_eq!(table["mcp_servers"].as_table().unwrap().len(), 2);
        let mut other = vec!["claude".into()];
        launch("shop", "clerk", &mut other);
        assert_eq!(other, ["claude"]);
        eng.db.update_tree("website", |t| t.owner_role_handle = Some("lead".into())).unwrap();
        let lead = agent_caller(&eng, "website", "lead");
        fs::create_dir_all(dir.join("home")).unwrap();
        let fake = write_fake_script(
            &dir,
            "fake-login",
            r#"#!/bin/sh
echo "$$" >> starts
printf '%s\n' 'https://login.example/consent?state=sample'
read -r reply
test "$reply" = 'http://127.0.0.1:1/callback?state=sample&code=demo'
"#,
        );
        eng.agy_auth.override_cli(CliKind::Codex, fake);
        assert!(!ask(&eng, &lead, request(Mcp::SignIn { name: "linear".into(), harness: CliKind::Codex })).ok);
        let start = |harness| ask(&eng, &cli, request(Mcp::SignIn { name: "linear".into(), harness }));
        assert!(!start(CliKind::Claude).ok);
        assert!(matches!(start(CliKind::Codex).data, Some(ResponseData::McpSignIn(_))));
        let starts = || fs::read_to_string(dir.join("home/starts")).unwrap();
        assert!(!start(CliKind::Codex).ok);
        assert_eq!(starts().lines().count(), 1);
        let finish = || request(Mcp::Finish { name: "linear".into(), callback: Callback("http://127.0.0.1:1/callback?state=sample&code=demo".into()) });
        assert!(!ask(&eng, &lead, finish()).ok);
        let Some(ResponseData::McpServers(done)) = ask(&eng, &cli, finish()).data else { panic!() };
        assert!(matches!(done.managed[0].status, Status::SignedIn { harness: CliKind::Codex }));
        assert!(!ask(&eng, &cli, finish()).ok);
        for change in [Mcp::Edit { name: "linear".into(), harnesses: vec![CliKind::Codex], transport: server() }, Mcp::Remove { name: "linear".into() }] {
            assert!(start(CliKind::Codex).ok);
            let pid: i32 = starts().lines().last().unwrap().parse().unwrap();
            assert!(crate::pool::managed::process(pid).is_ok());
            assert!(ask(&eng, &cli, request(change)).ok);
            until("the old login was not reaped", 10, &|| crate::pool::managed::process(pid).is_err_and(|e| e.raw_os_error() == Some(libc::ESRCH)));
            assert!(!ask(&eng, &cli, finish()).ok);
        }
        let host = Request::Mcp { tree_id: "website".into(), scope: Scope::Host, change: add("linear", server()) };
        assert!(!ask(&eng, &lead, host.clone()).ok);
        assert!(ask(&eng, &cli, host).ok);
        launch("shop", "clerk", &mut other);
        assert_eq!(other.join(" ").matches(url).count(), 1);
    }

    // test_engine() registers the whole of /var/tmp as a project. When
    // scratch is there too, that project would own every checkout below.
    fn engine_without_projects() -> (Arc<ArmadaEngine>, TestDir) {
        let dir = short_test_dir("host");
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("rpc"), home, "olo-agent-armada".into(), dir.join("run")).unwrap();
        eng.keep_test_dir(&dir);
        (eng, dir)
    }

    #[test]
    fn host_entries_work_without_a_project_and_use_the_host_home() {
        let (eng, dir) = engine_without_projects();
        let home = dir.join("home");
        let who = CallerContext::operator();
        let host = |change| ask(&eng, &who, Request::Mcp { tree_id: String::new(), scope: Scope::Host, change });
        let Some(ResponseData::McpServers(list)) = host(Mcp::List).data else { panic!() };
        assert!(list.affected_projects.is_empty());
        assert!(ask(&eng, &who, Request::Skill { tree_id: String::new(), scope: Scope::Host, change: Skill::List }).ok);
        let program = Transport::Stdio { command: "/bin/sh".into(), args: vec!["-c".into(), "read -r init; pwd > location".into()], env_bindings: Default::default() };
        assert!(host(add("demo", program)).ok);
        let Some(ResponseData::McpServers(report)) = host(Mcp::Test { name: "demo".into() }).data else { panic!() };
        assert!(matches!(report.managed[0].status, Status::Failed));
        assert_eq!(fs::read_to_string(home.join("location")).unwrap().trim(), home.to_str().unwrap());
    }

    #[test]
    fn agent_paths_survive_a_relative_state_dir_and_an_older_skill_bundle() {
        use sha2::{Digest, Sha256};
        let (eng, dir) = two_projects_in(utf8_dir());
        let work = dir.join("work");
        let source = work.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        eng.db.update_tree("website", |t| t.root_cwd = work.display().to_string()).unwrap();
        let harnesses = vec![CliKind::Claude, CliKind::Codex, CliKind::Pi];
        let change = Skill::Import { name: "notes".into(), source: "source".into(), harnesses, preview: false };
        let added = ask(&eng, &CallerContext::operator(), Request::Skill { tree_id: "website".into(), scope: Scope::Project, change });
        assert!(added.ok, "{:?}", added.error);
        fs::remove_dir_all(source).unwrap();

        // Recreate the registry and links an older daemon wrote with a relative --state-dir.
        let to_root: PathBuf = std::env::current_dir().unwrap().ancestors().skip(1).map(|_| "..").collect();
        let state = to_root.join(eng.state_dir.strip_prefix("/").unwrap());
        let mut row = eng.db.all_skills().unwrap().pop().unwrap();
        let object = state.join("skills/objects").join(&row.revision);
        row.copies[0].folder = object.display().to_string();
        eng.db.save_integration(&row.id, &row.projects, "skill", &row.name, Some(&row)).unwrap();
        let key = serde_json::to_vec(&("olo-armada-project", [(&row.name, &row.revision)])).unwrap();
        let hash: String = Sha256::digest(key).iter().map(|b| format!("{b:02x}")).collect();
        let bundle = state.join("skills/bundles").join(hash);
        let codex = dir.join("account");
        let links = codex.join("skills/olo-armada-managed");
        fs::create_dir_all(bundle.join("skills")).unwrap();
        fs::create_dir_all(&links).unwrap();
        let old = links.join(format!("notes-{}", row.revision));
        for path in [bundle.join("skills/notes"), old.clone()] {
            symlink(object.join("notes"), path).unwrap();
        }
        ended(eng);

        let eng = ArmadaEngine::open_in(state, dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let held = crate::folder_brings::Held::open(&work).unwrap();
        let mut agent = eng.db.get_agent("website", "qa").unwrap();
        agent.manifest.cwd = work.display().to_string();
        assert!(files::agent_files_dir(&eng, &agent.agent_id).unwrap().is_absolute());
        assert!(files::agent_pins_dir(&eng, &agent.agent_id).unwrap().is_absolute());
        for cli in [CliKind::Claude, CliKind::Codex, CliKind::Pi] {
            agent.manifest.cli = cli;
            let mut args = vec!["program".into()];
            eng.managed_skills(&agent, &held, [&codex, &codex], None, &dir.join("run"), &mut args).unwrap();
            let skill = match cli {
                CliKind::Claude => Path::new(&args[2]).join("skills/notes"),
                CliKind::Codex => old.clone(),
                _ => PathBuf::from(&args[2]),
            };
            assert!(skill.is_absolute(), "{cli:?} received {skill:?}");
            assert_eq!(fs::read_to_string(skill.join("SKILL.md")).unwrap(), "Read the draft");
        }

        // A different installation can have the same revision.
        let other = Path::new("other/skills/objects").join(&row.revision).join("notes");
        fs::remove_file(&old).unwrap();
        symlink(&other, &old).unwrap();
        agent.manifest.cli = CliKind::Codex;
        assert!(eng.managed_skills(&agent, &held, [&codex, &codex], None, &dir.join("run"), &mut vec!["codex".into()]).is_err());
        assert_eq!(fs::read_link(old).unwrap(), other);
    }

    #[test]
    fn agent_paths_keep_the_original_home_and_runtime_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::fs::DirBuilderExt as _;
        let dir = utf8_dir();
        let home = dir.join(OsStr::from_bytes(b"home-\xff"));
        let run = dir.join(OsStr::from_bytes(b"r-\xfe"));
        fs::DirBuilder::new().mode(0o700).create(&run).unwrap();
        fs::create_dir(&home).unwrap();
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), home.clone(), "sam".into(), run.clone()).unwrap();
        project(&eng, "t");
        let mut manifest = AgentManifest::minimal("t", "check", CliKind::Command, dir.to_str().unwrap());
        let script = r#"printf '%s\0' "$HOME" "$XDG_RUNTIME_DIR" "$OLO_ARMADA_SOCK" "$SSH_AUTH_SOCK" > paths.part && mv paths.part paths"#;
        manifest.flags = vec!["/bin/sh".into(), "-c".into(), script.into()];
        let reply = ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: true });
        assert!(reply.ok, "{:?}", reply.error);
        let paths = dir.join("paths");
        until("the agent reported its folders and sockets", 10, &|| paths.exists());
        let bytes = fs::read(paths).unwrap();
        let paths: Vec<_> = bytes.split(|&b| b == 0).map(|p| Path::new(OsStr::from_bytes(p))).collect();
        assert_eq!(paths[0], home);
        for path in &paths[1..4] {
            assert!(path.starts_with(&run), "{path:?} is outside {run:?}");
        }
    }

    #[test]
    fn agent_paths_skip_a_codex_home_stripped_from_the_run() {
        let (eng, dir) = test_engine_in(utf8_dir());
        let mut manifest = AgentManifest::minimal("t", "writer", CliKind::Codex, dir.to_str().unwrap());
        manifest.env.insert("CODEX_HOME".into(), "other".into());
        manifest.env_strip.push("CODEX_HOME".into());
        eng.db.upsert_agent(&manifest).unwrap();
        for (home, expected) in [(dir.join("other"), false), (eng.home_dir.join(".codex"), true)] {
            let id = new_id();
            let record = serde_json::json!({"type":"session_meta", "payload":{"id":id, "cwd":manifest.cwd}});
            let day = home.join("sessions/2026/12/23");
            fs::create_dir_all(&day).unwrap();
            fs::write(day.join(format!("rollout-2026-12-23T08-00-00-{id}.jsonl")), format!("{record}\n")).unwrap();
            let choose = Request::SessionUse { tree_id: "t".into(), handle: "writer".into(), conversation_id: Some(id), conversation_cli: Some(CliKind::Codex) };
            let answer = ask(&eng, &CallerContext::operator(), choose);
            assert_eq!(answer.ok, expected, "{home:?}: {:?}", answer.error);
        }
    }

    #[test]
    fn agent_paths_find_pi_sessions_only_in_the_folder_pi_uses() {
        let (eng, dir) = test_engine_in(utf8_dir());
        let mut manifest = AgentManifest::minimal("t", "writer", CliKind::Pi, dir.to_str().unwrap());
        manifest.env.insert("PI_CODING_AGENT_SESSION_DIR".into(), "old".into());
        manifest.env.insert("PI_CODING_AGENT_DIR".into(), "other".into());
        manifest.env_strip = vec!["PI_CODING_AGENT_SESSION_DIR".into(), "PI_CODING_AGENT_DIR".into()];
        manifest.flags = vec!["--agent-dir".into(), "selected".into(), "--".into(), "--agent-dir".into(), "other".into()];
        eng.db.upsert_agent(&manifest).unwrap();
        for (folder, expected) in [("old", false), ("other/sessions", false), ("selected/sessions", true)] {
            let id = new_id();
            let record = serde_json::json!({"type":"session", "id":id, "cwd":manifest.cwd});
            let root = dir.join(folder);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join(format!("2026-12-23_{id}.jsonl")), format!("{record}\n")).unwrap();
            let choose = Request::SessionUse { tree_id: "t".into(), handle: "writer".into(), conversation_id: Some(id), conversation_cli: Some(CliKind::Pi) };
            let answer = ask(&eng, &CallerContext::operator(), choose);
            assert_eq!(answer.ok, expected, "{folder}: {:?}", answer.error);
        }

        let source = dir.join("source");
        let records = source.join(".pi/agent/sessions");
        fs::create_dir_all(&records).unwrap();
        let id = new_id();
        let file = format!("2026-12-23_{id}.jsonl");
        let record = serde_json::json!({"type":"session", "id":id, "cwd":manifest.cwd});
        let longer = format!("2026-12-23_{id}0.jsonl");
        let other = serde_json::json!({"type":"session", "id":new_id(), "cwd":manifest.cwd});
        let import = Request::SessionImport {
            tree_id: "t".into(),
            handle: "writer".into(),
            cli: CliKind::Pi,
            source_home: source.display().to_string(),
            conversation_id: id,
            source_cwd: manifest.cwd,
            target_cwd: None,
        };
        for (name, header) in [(&longer, &record), (&file, &other)] {
            fs::write(records.join(name), format!("{header}\n")).unwrap();
            let answer = ask(&eng, &CallerContext::operator(), import.clone());
            assert_eq!(answer.error_code.as_deref(), Some("import_failed"), "accepted {name} with header {header}");
            fs::remove_file(records.join(name)).unwrap();
        }
        fs::write(records.join(&file), format!("{record}\n")).unwrap();
        let answer = ask(&eng, &CallerContext::operator(), import);
        assert!(answer.ok, "{:?}", answer.error);
        assert!(dir.join("selected/sessions").join(file).is_file());
    }

    #[test]
    fn shared_skills_follow_project_membership_without_writing_the_checkout() {
        let (eng, dir) = two_projects();
        let who = CallerContext::operator();
        let root = dir.join("work");
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "original").unwrap();
        let personal = eng.home_dir.join(".agents/skills/private");
        fs::create_dir_all(&personal).unwrap();
        fs::write(personal.join("SKILL.md"), "personal").unwrap();
        let repo = root.join(".agents/skills/local");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("SKILL.md"), "from repo").unwrap();
        for id in ["website", "shop"] {
            eng.db.update_tree(id, |t| t.root_cwd = root.display().to_string()).unwrap();
        }
        let group = Selection::Projects(vec!["website".into(), "shop".into(), "shop".into()]);
        let skill = |tree: &str, change| Request::Skill { tree_id: tree.into(), scope: Scope::Project, change };
        let programs = vec![CliKind::Codex, CliKind::Claude, CliKind::Pi, CliKind::Antigravity];
        let import = |preview| group.clone().request(skill("website", Skill::Import { name: "notes".into(), source: "source".into(), harnesses: programs.clone(), preview }));
        assert!(ask(&eng, &who, import(true)).ok);
        assert!(!eng.state_dir.join("skills/objects").exists());
        eng.db.update_tree("website", |t| t.owner_role_handle = Some("lead".into())).unwrap();
        let lead = agent_caller(&eng, "website", "lead");
        assert!(!ask(&eng, &lead, import(false)).ok);
        let response = ask(&eng, &who, import(false));
        assert!(response.ok, "{:?}", response.error);
        let list = |id| {
            let Some(ResponseData::ManagedSkills(list)) = ask(&eng, &who, skill(id, Skill::List)).data else { panic!() };
            list.skills
        };
        let row = list("website").pop().unwrap();
        assert_eq!(row.projects, ["shop", "website"]);
        assert_eq!(list("shop")[0].id, row.id);
        assert_eq!(list("website").len(), 1);
        assert_eq!(row.copies.len(), 1);
        let object = PathBuf::from(&row.copies[0].folder).join("notes");
        assert!(object.starts_with(&eng.state_dir));
        assert!(!root.join(".agents/skills/notes").exists() && !root.join(".claude").exists());
        fs::write(source.join("SKILL.md"), "new").unwrap();
        assert_eq!(fs::read_to_string(object.join("SKILL.md")).unwrap(), "original");
        let remove = || skill("website", Skill::Remove { name: "notes".into() });
        assert!(!ask(&eng, &who, remove()).ok);
        assert!(!ask(&eng, &lead, remove()).ok);
        let retry = skill("website", Skill::Import { name: "notes".into(), source: "source".into(), harnesses: programs.clone(), preview: false });
        assert!(!ask(&eng, &lead, retry).ok);
        assert_eq!(fs::read_dir(eng.state_dir.join("skills/objects")).unwrap().count(), 1);
        let pool = dir.join("pool");
        let rules = dir.join("rules");
        fs::create_dir_all(&pool).unwrap();
        fs::create_dir_all(&rules).unwrap();
        fs::write(
            pool.join("config.toml"),
            r#"
            [[skills.config]]
            path = "/old/SKILL.md"
            enabled = false
            [[skills.config]]
            name = "retired"
            enabled = false
            [[skills.config]]
            name = "checked"
            enabled = true
        "#,
        )
        .unwrap();
        let run = dir.join("a-run");
        let copied = |tree: &str, cli| {
            let mut a = eng.db.get_agent("website", "qa").unwrap();
            a.manifest.cli = cli;
            a.manifest.tree_id = tree.into();
            a.manifest.cwd = root.display().to_string();
            let mut args = vec!["program".into(), "--".into(), "input".into()];
            if tree == "t" {
                args.splice(1..1, ["-c".into(), "skills.config=[{name='from-flag',enabled=true}]".into(), "skills=not-TOML!".into()]);
            }
            fs::create_dir(&run).unwrap();
            let held = crate::folder_brings::Held::open(&root).unwrap();
            eng.managed_skills(&a, &held, [&pool, &pool], Some(&rules), &run, &mut args).unwrap();
            let copy = fs::read_to_string(run.join("skills/.agents/skills/notes/SKILL.md")).ok();
            crate::endpoints::remove_run(&run).unwrap();
            assert_eq!(args.last().unwrap(), "input");
            assert_eq!(args.contains(&run.join("skills").display().to_string()), copy.is_some());
            (args, copy)
        };
        let launch = |tree: &str, cli| copied(tree, cli).0;
        assert_eq!(launch("website", CliKind::Codex).len(), 3);
        let hidden = launch("t", CliKind::Codex);
        let merged = hidden.iter().rev().find(|s| s.starts_with("skills.config=")).unwrap().parse::<toml::Table>().unwrap();
        let config_rules = merged["skills"]["config"].as_array().unwrap();
        assert_eq!(config_rules.len(), 5);
        assert_eq!(config_rules[0]["path"].as_str(), Some("/old/SKILL.md"));
        for (rule, (name, enabled)) in config_rules[1..4].iter().zip([("retired", false), ("checked", true), ("from-flag", true)]) {
            assert_eq!((rule["name"].as_str(), rule["enabled"].as_bool()), (Some(name), Some(enabled)));
        }
        assert!(config_rules[4]["path"].as_str().unwrap().contains("olo-armada-managed"));
        assert_eq!(config_rules[4]["enabled"].as_bool(), Some(false));
        assert_eq!(launch("shop", CliKind::Pi)[2], object.to_str().unwrap());
        let args = launch("website", CliKind::Claude);
        assert_eq!(args[1], "--plugin-dir");
        let config = fs::read(PathBuf::from(&args[2]).join(".claude-plugin/plugin.json")).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&config).unwrap()["name"], "olo-armada-project");
        assert!(std::path::Path::new(&args[2]).join("skills/notes/SKILL.md").exists());
        assert_eq!(copied("shop", CliKind::Antigravity).1.as_deref(), Some("original"));
        assert!(ask(&eng, &who, Selection::Projects(vec!["website".into()]).request(skill("shop", Skill::Assign { name: "notes".into(), harnesses: programs }))).ok);
        assert!(list("shop").is_empty());
        assert_eq!(copied("shop", CliKind::Antigravity).1, None);
        let stale = ask(&eng, &who, group.request(remove()));
        assert!(!stale.ok && stale.error.as_ref().is_some_and(|why| why.contains("projects")), "{:?}", stale.error);
        assert_eq!(list("website")[0].id, row.id);
        assert!(ask(&eng, &who, remove()).ok);
        assert_eq!(launch("website", CliKind::Codex).len(), 3);
        assert_eq!(fs::read_to_string(repo.join("SKILL.md")).unwrap(), "from repo");
        assert_eq!(fs::read_to_string(personal.join("SKILL.md")).unwrap(), "personal");
    }

    #[test]
    fn a_refused_skill_import_explains_the_name_limit_before_reading_the_source() {
        let (eng, _dir) = two_projects();
        for name in ["_notes", "daily notes", "résumé", &"x".repeat(65)] {
            let change = Skill::Import { name: name.into(), source: "absent".into(), harnesses: vec![CliKind::Codex], preview: true };
            let reply = ask(&eng, &CallerContext::operator(), Request::Skill { tree_id: "website".into(), scope: Scope::Project, change });
            let why = reply.error.expect("an invalid name was accepted");
            assert!(why.contains("64") && why.contains("ASCII"), "{why}");
        }
    }

    #[test]
    fn a_skill_import_distinguishes_a_missing_source_from_a_failed_save() {
        let (eng, dir) = two_projects_in(utf8_dir());
        eng.db.update_tree("website", |t| t.root_cwd = dir.display().to_string()).unwrap();
        let import = |preview| {
            let change = Skill::Import { name: "notes".into(), source: "source".into(), harnesses: vec![CliKind::Claude], preview };
            ask(&eng, &CallerContext::operator(), Request::Skill { tree_id: "website".into(), scope: Scope::Project, change })
        };
        let missing = import(true).error.expect("preview accepted a missing folder");
        assert!(missing.contains("SKILL.md"), "{missing}");
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        let objects = eng.state_dir.join("skills/objects");
        fs::create_dir_all(objects.parent().unwrap()).unwrap();
        fs::write(&objects, "keep").unwrap();
        assert!(import(true).ok);
        let failed = import(false).error.expect("saved through a file");
        assert!(failed.contains("skills") && failed.contains("host"), "{failed}");
        assert_eq!(fs::read_to_string(&objects).unwrap(), "keep");
        fs::remove_file(&objects).unwrap();
        assert!(import(false).ok, "the failed save took the skill name");
    }

    #[test]
    fn claude_only_gets_the_plugin_and_skills_armada_saved() {
        let (eng, dir) = two_projects_in(utf8_dir());
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        eng.db.update_tree("website", |t| t.root_cwd = dir.display().to_string()).unwrap();
        let change = Skill::Import { name: "notes".into(), source: "source".into(), harnesses: vec![CliKind::Claude], preview: false };
        let added = ask(&eng, &CallerContext::operator(), Request::Skill { tree_id: "website".into(), scope: Scope::Project, change });
        assert!(added.ok, "{:?}", added.error);

        let held = crate::folder_brings::Held::open(&dir).unwrap();
        let mut agent = eng.db.get_agent("website", "qa").unwrap();
        agent.manifest.cli = CliKind::Claude;
        let launch = || {
            let mut args = vec!["claude".into()];
            eng.managed_skills(&agent, &held, [&dir, &dir], None, &dir.join("run"), &mut args).map(|_| PathBuf::from(&args[2]))
        };
        let plugin = launch().unwrap();
        assert_eq!(launch().unwrap(), plugin);
        let manifest = plugin.join(".claude-plugin/plugin.json");
        let original = fs::read(&manifest).unwrap();
        fs::write(&manifest, r#"{"name":"other"}"#).unwrap();
        assert!(launch().is_err(), "passed a changed plugin to Claude");
        fs::write(&manifest, original).unwrap();
        fs::create_dir(plugin.join("hooks")).unwrap();
        assert!(launch().is_err(), "passed extra files to Claude");
        fs::remove_dir(plugin.join("hooks")).unwrap();
        let skill = plugin.join("skills/notes");
        let saved = fs::read_link(&skill).unwrap();
        fs::remove_file(&skill).unwrap();
        symlink(&source, &skill).unwrap();
        assert!(launch().is_err(), "passed the mutable source in place of the saved skill");
        fs::remove_file(&skill).unwrap();
        symlink(&saved, &skill).unwrap();
        fs::remove_file(saved.join("SKILL.md")).unwrap();
        let (_, why) = launch().expect_err("passed a missing skill to Claude");
        assert!(why.contains("saved skill"), "{why}");
    }

    /// A Codex agent of project `website`, and a skill of project `shop` alone, which it is to
    /// be told not to use where it finds it in its account.
    fn another_projects_skill(eng: &Arc<ArmadaEngine>, dir: &Path) -> crate::db::StoredAgent {
        let source = dir.join("shop/source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        eng.db.update_tree("shop", |t| t.root_cwd = dir.join("shop").display().to_string()).unwrap();
        let import = Skill::Import { name: "notes".into(), source: "source".into(), harnesses: vec![CliKind::Codex], preview: false };
        let added = ask(eng, &CallerContext::operator(), Request::Skill { tree_id: "shop".into(), scope: Scope::Project, change: import });
        assert!(added.ok, "{:?}", added.error);
        eng.db.get_agent("website", "qa").unwrap()
    }

    /// Codex's home beside its agent's folder is looked in for skills of Armada's where it was
    /// as the start began, though the folder both are in was moved since. For an agent with no
    /// skills nothing is made or removed in one put there, and whether old links are cleared
    /// from its own is by what that is, a repository or one with a link to its skills, not by
    /// what was put there. (A link of another agent's was removed, and a home made where there
    /// was none.) While it is where it was, that asks nothing of the agent's own folder, whose
    /// mount may not answer.
    #[test]
    fn codexs_home_beside_its_agents_folder_is_looked_in_where_it_was() {
        use crate::folder_brings::{Held, tests::as_asked};
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let [site, home] = ["site", "site/account"].map(|name| dir.join(name));
        let old = "skills/olo-armada-managed/notes";
        let site_with = |what: &str| {
            fs::create_dir_all(site.join("work")).unwrap();
            if what.contains("elsewhere") {
                fs::create_dir_all(&home).unwrap();
                fs::create_dir(site.join("elsewhere")).unwrap();
                symlink("../elsewhere", home.join("skills")).unwrap();
            }
            if what.contains("link") {
                fs::create_dir_all(home.join(old).parent().unwrap()).unwrap();
                symlink(eng.state_dir.join("skills/objects/notes"), home.join(old)).unwrap();
            }
            if what.contains("repository away") {
                fs::create_dir_all(&home).unwrap();
                symlink("../away/.git", home.join(".git")).unwrap();
            } else if what.contains("repository") {
                fs::create_dir(home.join(".git")).unwrap();
            }
        };
        let told = |held: &Held| {
            let mut args = vec!["codex".into()];
            eng.managed_skills(&codex, held, [&home, &home], None, Path::new(""), &mut args).map(|()| args.len())
        };
        site_with("repository away");
        // (From the agent's folder, the only way to that home is up, as it is from that home to
        // where its link leads.)
        let held = Held::open(&site.join("work")).unwrap();
        as_asked(|name| assert!(name != "..", "looked up from the agent's folder"));
        assert_eq!(told(&held).unwrap(), 1);
        as_asked(|_| {});
        fs::remove_dir_all(&site).unwrap();

        let aside = dir.join("aside");
        let mut wrong = vec![];
        for anothers in [false, true] {
            if anothers {
                another_projects_skill(&eng, &dir);
            }
            for (had, has, cleared) in [
                ("", "link", true),
                ("link", "", true),
                ("link", "link", true),
                ("link", "link, repository", true),
                ("link", "link elsewhere", true),
                ("link, repository", "", false),
                ("link, repository away", "", false),
                ("link elsewhere", "", false),
            ] {
                site_with(had);
                // (Nothing is asked of it before the move, or it would know the way.)
                let held = Held::open(&site.join("work")).unwrap();
                fs::rename(&site, &aside).unwrap();
                site_with(has);
                let started = told(&held).ok();
                if home.exists() == has.is_empty() || home.join(old).is_symlink() != has.contains("link") {
                    wrong.push(("another account was changed", had, has, anothers));
                }
                if aside.join("account").join(old).is_symlink() == cleared || started != cleared.then_some(if anothers { 3 } else { 1 }) {
                    wrong.push(("not as its own account is", had, has, anothers));
                }
                fs::remove_dir_all(&site).unwrap();
                fs::remove_dir_all(&aside).unwrap();
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// Codex's home can be replaced as a start looks in it for old links. By a link to its skills,
    /// it is refused as it was, though there is nothing in the one put there. (It was looked for
    /// again by its name, and the start went on.)
    #[test]
    fn an_account_replaced_as_it_is_looked_in_is_judged_as_it_was() {
        use crate::folder_brings::{Held, tests::as_asked};
        for link in ["skills", "skills/olo-armada-managed"] {
            let (eng, dir) = two_projects();
            let codex = eng.db.get_agent("website", "qa").unwrap();
            let [work, home, aside, elsewhere] = ["work", "account", "aside", "elsewhere"].map(|name| dir.join(name));
            let link = Path::new(link);
            let managed = Path::new("skills/olo-armada-managed").strip_prefix(link).unwrap();
            for folder in [&work, home.join(link).parent().unwrap(), &elsewhere] {
                fs::create_dir_all(folder).unwrap();
            }
            symlink(&elsewhere, home.join(link)).unwrap();
            let old = elsewhere.join(managed).join("notes");
            fs::create_dir_all(old.parent().unwrap()).unwrap();
            symlink(eng.state_dir.join("skills/objects/notes"), &old).unwrap();
            let held = Held::open(&work).unwrap();
            let start = || eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]);
            let before = start().unwrap_err();
            let (name, account) = (link.file_name().unwrap().to_owned(), home.clone());
            as_asked(move |asked| {
                if asked == name && !aside.exists() {
                    fs::rename(&account, &aside).unwrap();
                    fs::create_dir(&account).unwrap();
                }
            });
            let replaced = start();
            as_asked(|_| {});
            assert_eq!(replaced, Err(before), "by a link at {link:?}");
            assert!(old.is_symlink() && fs::read_dir(&home).unwrap().next().is_none());
        }
    }

    /// A link to an account's skills can become a folder as a start looks for old links there.
    /// By either the start goes on: nothing is where the link leads, and the folder is empty.
    /// (It was looked up twice, and the start refused for a link to a folder that is there.)
    #[test]
    fn a_link_to_an_accounts_skills_is_one_thing_or_the_other() {
        use crate::folder_brings::{Held, tests::as_asked};
        for nth in 1..=4 {
            let (eng, dir) = two_projects();
            let codex = eng.db.get_agent("website", "qa").unwrap();
            let [work, home] = ["work", "account"].map(|name| dir.join(name));
            for folder in [&work, &home] {
                fs::create_dir(folder).unwrap();
            }
            let skills = home.join("skills");
            symlink("nowhere", &skills).unwrap();
            let held = Held::open(&work).unwrap();
            let mut asked = 0;
            as_asked(move |name| {
                asked += usize::from(name == "skills");
                if asked == nth && skills.is_symlink() {
                    fs::remove_file(&skills).unwrap();
                    fs::create_dir_all(skills.join("olo-armada-managed")).unwrap();
                }
            });
            let started = eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]);
            as_asked(|_| {});
            assert_eq!(started, Ok(()), "a folder by lookup {nth}");
        }
    }

    #[test]
    fn codex_skill_links_wait_for_a_readable_repository_check() {
        use crate::folder_brings::{Held, tests::as_failing};
        let (eng, dir) = two_projects();
        let mut codex = another_projects_skill(&eng, &dir);
        codex.manifest.tree_id = "shop".into();
        let home = dir.join("account");
        fs::create_dir(&home).unwrap();
        let held = Held::open(&dir.join("shop")).unwrap();
        let start = || eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]);
        as_failing(Some(".git"));
        let refused = start();
        as_failing(None);
        assert!(refused.is_err() && !home.join("skills").exists());
        symlink("missing", home.join(".git")).unwrap();
        let (_, why) = start().unwrap_err();
        assert!(why.contains(".git") && !home.join("skills").exists(), "{why}");
        fs::remove_file(home.join(".git")).unwrap();
        start().unwrap();
        assert!(home.join("skills/olo-armada-managed").is_dir());
    }

    #[test]
    fn codex_skill_setup_names_the_settings_or_links_that_need_attention() {
        let (eng, dir) = two_projects();
        let codex = another_projects_skill(&eng, &dir);
        let home = dir.join("account");
        let work = dir.join("project");
        fs::create_dir_all(work.join(".git")).unwrap();
        fs::create_dir(&home).unwrap();
        let held = crate::folder_brings::Held::open(&work).unwrap();
        let start = || eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]);
        let config = home.join("config.toml");
        for (value, setting) in [("[unfinished", "config.toml"), ("skills.config = 1", "skills.config")] {
            fs::write(&config, value).unwrap();
            let (_, why) = start().unwrap_err();
            assert!(why.contains(setting), "{why}");
        }
        fs::remove_file(config).unwrap();
        let links = home.join("skills/olo-armada-managed");
        fs::create_dir_all(&links).unwrap();
        let file = links.join("notes");
        fs::write(&file, "keep this").unwrap();
        let (_, why) = start().unwrap_err();
        assert!(why.contains("skills/olo-armada-managed"), "{why}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep this");
        fs::remove_file(file).unwrap();
        start().unwrap();
    }

    #[test]
    #[ignore = "live: changes the working folder of its own private process"]
    fn a_saved_relative_agent_folder_keeps_its_project_skill_rules() {
        use crate::folder_brings::Held;
        let Some(root) = isolated_pool("managed_integration_tests::a_saved_relative_agent_folder_keeps_its_project_skill_rules", &["private"]) else { return };
        let (eng, dir) = two_projects();
        let mut codex = another_projects_skill(&eng, &dir);
        let project = root.join("project");
        let daemon = project.join("service");
        let account = root.join("account");
        fs::create_dir_all(daemon.join("work")).unwrap();
        symlink("work", daemon.join("link")).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".codex")).unwrap();
        fs::write(project.join(".codex/config.toml"), "[[skills.config]]\nname = 'keep-disabled'\nenabled = false\n").unwrap();
        fs::create_dir(root.join(".codex")).unwrap();
        fs::write(root.join(".codex/config.toml"), "[[skills.config]]\nname = 'outside'\nenabled = true\n").unwrap();
        std::env::set_current_dir(&daemon).unwrap();
        let mut launch = |path: &Path| {
            codex.manifest.cwd = path.display().to_string();
            let held = Held::open(path).unwrap();
            let mut args = vec!["codex".into()];
            eng.managed_skills(&codex, &held, [&account, &account], None, Path::new(""), &mut args).unwrap();
            assert!(!args.iter().any(|s| s.contains("outside")), "included rules above the project");
            args.iter().any(|s| s.contains("keep-disabled"))
        };
        assert!(launch(&daemon.join("work")));
        assert!(launch(Path::new("work")), "dropped the project's skills.config");
        assert!(launch(Path::new("link/")));
        fs::create_dir(daemon.join(".git")).unwrap();
        assert!(!launch(Path::new("work")), "read past a nearer project");
        std::env::set_current_dir(&root).unwrap();
    }

    #[test]
    fn codex_skill_rules_stop_at_an_unreadable_project_boundary() {
        use crate::folder_brings::{Held, tests::as_failing};
        let (eng, dir) = two_projects();
        let codex = another_projects_skill(&eng, &dir);
        let home = dir.join("account");
        let work = dir.join("studio");
        fs::create_dir_all(work.join(".git")).unwrap();
        fs::create_dir(dir.join(".codex")).unwrap();
        fs::write(dir.join(".codex/config.toml"), "[[skills.config]]\nname = 'outside'\nenabled = true\n").unwrap();
        let held = Held::open(&work).unwrap();
        let start = |argv: &mut Vec<String>| eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), argv);
        let mut argv = vec!["codex".into()];
        as_failing(Some(".git"));
        let refused = start(&mut argv);
        as_failing(None);
        assert!(refused.is_err() && argv.len() == 1, "loaded {argv:?}");
        start(&mut argv).unwrap();
        assert!(argv.len() > 1 && !argv.iter().any(|arg| arg.contains("outside")));
    }

    #[test]
    fn codex_skill_links_stay_in_a_repository_known_by_another_name() {
        use crate::folder_brings::Held;
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let [home, alias] = ["account", "other"].map(|name| dir.join(name));
        let old = home.join("skills/olo-armada-managed/notes");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        symlink(eng.state_dir.join("skills/objects/notes"), &old).unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        let held = Held::open(&home.join(".git")).unwrap();
        // A rename gives the same folder a second path, as a bind mount can.
        fs::rename(&home, &alias).unwrap();
        fs::rename(alias.join(".git"), alias.join("aside")).unwrap();
        let started = eng.managed_skills(&codex, &held, [&alias, &alias], None, Path::new(""), &mut vec!["codex".into()]);
        fs::rename(alias.join("aside"), alias.join(".git")).unwrap();
        fs::rename(&alias, &home).unwrap();
        held.in_place().unwrap();
        assert!(started.is_err() && old.is_symlink());
    }

    /// Where it can't be told whether an account is a repository, its old links stay and the
    /// start is refused. With none to clear, it goes on. (It was taken for none.)
    #[test]
    fn an_account_that_may_be_a_repository_is_left_alone() {
        use crate::folder_brings::{Held, tests::as_failing};
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let [work, home] = ["work", "account"].map(|name| dir.join(name));
        for folder in [&work, &home] {
            fs::create_dir(folder).unwrap();
        }
        let held = Held::open(&work).unwrap();
        let start = || eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]).is_ok();
        as_failing(Some(".git"));
        assert!(start());
        let old = home.join("skills/olo-armada-managed/notes");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        symlink(eng.state_dir.join("skills/objects/notes"), &old).unwrap();
        assert_eq!((start(), old.is_symlink()), (false, true));
        as_failing(None);
        assert_eq!((start(), old.is_symlink()), (true, false));
    }

    /// An agent can be at work inside its own account's `.git`, there or by a link. That account
    /// is a repository then, though its `.git` is away as it is looked for, and its old links
    /// stay. (They were cleared, and with `.git` back by the last look at the way to the agent's
    /// folder, the start went on.)
    #[test]
    fn an_account_whose_repository_its_agent_is_in_is_left_alone() {
        use crate::folder_brings::{Held, tests::as_asked};
        for linked in [false, true] {
            let (eng, dir) = two_projects();
            let codex = eng.db.get_agent("website", "qa").unwrap();
            let home = dir.join("account");
            let [git, aside, old] = [".git", "aside", "skills/olo-armada-managed/notes"].map(|name| home.join(name));
            fs::create_dir_all(old.parent().unwrap()).unwrap();
            symlink(eng.state_dir.join("skills/objects/notes"), &old).unwrap();
            if linked {
                fs::create_dir(dir.join("kept")).unwrap();
                symlink("../kept", &git).unwrap();
            }
            let work = git.join("worktrees/w");
            fs::create_dir_all(&work).unwrap();
            let held = Held::open(&work).unwrap();
            fs::rename(&git, &aside).unwrap();
            as_asked(move |name| {
                if name == "skills" && !git.exists() {
                    fs::rename(&aside, &git).unwrap();
                }
            });
            let started = eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]).is_ok();
            as_asked(|_| {});
            assert_eq!((started, old.is_symlink(), held.in_place().is_ok()), (false, true, true), "by a link: {linked}");
        }
    }

    /// The links to an account and the one to its skills are of one path, of which the kernel
    /// follows forty: with one more, whether anything is there can't be told.
    #[test]
    fn the_links_to_an_account_and_to_its_skills_are_counted_together() {
        use crate::folder_brings::Held;
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let [work, home] = ["work", "0"].map(|name| dir.join(name));
        for folder in [&work, &home] {
            fs::create_dir(folder).unwrap();
        }
        symlink("nowhere", home.join("skills")).unwrap();
        for n in 1..=40 {
            symlink((n - 1).to_string(), dir.join(n.to_string())).unwrap();
        }
        let started = |links: usize| {
            let home = dir.join(links.to_string());
            eng.managed_skills(&codex, &Held::open(&work).unwrap(), [&home, &home], None, Path::new(""), &mut vec!["codex".into()]).is_ok()
        };
        assert_eq!([39, 40].map(started), [true, false]);
        fs::remove_file(home.join("skills")).unwrap();
        assert!(started(40));
    }

    /// An agent can be at work on a skill in its own account. Old links are cleared from the
    /// skills its folder was in as the start began, not from others put in their place. (They
    /// were looked for by name there.)
    #[test]
    fn an_agent_in_its_accounts_skills_has_those_cleared() {
        use crate::folder_brings::Held;
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let home = dir.join("account");
        let [skills, aside] = ["skills", "aside"].map(|name| home.join(name));
        let link = || {
            let folder = skills.join("olo-armada-managed");
            fs::create_dir_all(&folder).unwrap();
            symlink(eng.state_dir.join("skills/objects/notes"), folder.join("notes")).unwrap();
        };
        link();
        fs::create_dir(skills.join("mine")).unwrap();
        let held = Held::open(&skills.join("mine")).unwrap();
        fs::rename(&skills, &aside).unwrap();
        link();
        eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()]).unwrap();
        assert_eq!([&skills, &aside].map(|skills| skills.join("olo-armada-managed/notes").is_symlink()), [true, false]);
    }

    /// Old links are cleared from an account where its run could go by their folder's path. A
    /// byte more, and nothing in it is changed. (Only the home's own path had to fit.)
    #[test]
    fn an_account_whose_skills_are_too_far_for_its_run_is_left_alone() {
        use crate::folder_brings::{Held, by_fd};
        let (eng, dir) = two_projects();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        let work = dir.join("work");
        fs::create_dir(&work).unwrap();
        for (length, cleared) in [(4095, true), (4096, false)] {
            let mut home = dir.join(length.to_string());
            let left = |home: &Path| length - home.join("skills/olo-armada-managed").as_os_str().len();
            while left(&home) > 0 {
                // (A name takes a `/` too, so none may leave but one byte.)
                let name = left(&home) - 1;
                home.push("d".repeat(if name > 200 { 150 } else { name }));
            }
            assert_eq!(left(&home), 0);
            fs::create_dir_all(&home).unwrap();
            let there = olo_armada_pty::open_folder(&home).unwrap();
            let skills = by_fd(&there).join("skills/olo-armada-managed");
            fs::create_dir_all(&skills).unwrap();
            symlink(eng.state_dir.join("skills/objects/notes"), skills.join("notes")).unwrap();
            let started = eng.managed_skills(&codex, &Held::open(&work).unwrap(), [&home, &home], None, Path::new(""), &mut vec!["codex".into()]);
            assert_eq!((started.is_ok(), skills.join("notes").is_symlink()), (cleared, !cleared), "{length} bytes");
        }
    }

    /// The first link in an account can be made for one agent just as the start of another,
    /// which has no skills, found none there. Once that skill is changed or removed, the link
    /// is old, and that start clears it all the same. (It went by what it had found, and Codex
    /// read the old skill.)
    #[test]
    fn a_link_made_as_a_start_looked_for_any_is_cleared_once_it_is_old() {
        use crate::folder_brings::{Held, tests::as_asked};
        let mut left = vec![];
        for removed in [false, true] {
            let (eng, dir) = two_projects();
            let codex = another_projects_skill(&eng, &dir);
            let (work, home, source) = (dir.join("work"), dir.join("account"), dir.join("shop/source/SKILL.md"));
            let skills = home.join("skills");
            for folder in [&work, &skills] {
                fs::create_dir_all(folder).unwrap();
            }
            let held = Held::open(&work).unwrap();
            let links = skills.join("olo-armada-managed");
            let mut other = codex.clone();
            other.manifest.tree_id = "shop".into();
            let (starting, home2, links2) = (eng.clone(), home.clone(), links.clone());
            let mut meanwhile = Some(move || {
                // (Held here, it would be waited for without end.)
                assert!(starting.integrations.files.try_lock().is_ok(), "looked in with the lock held");
                // (The folder it looks in is no longer that one, so it finds none.)
                fs::rename(&skills, home2.join("before")).unwrap();
                starting.managed_skills(&other, &Held::open(&work).unwrap(), [&home2, &home2], None, Path::new(""), &mut vec!["codex".into()]).unwrap();
                assert_eq!(fs::read_dir(links2).unwrap().count(), 1);
                fs::write(source, "Read the final").unwrap();
                let name = "notes".into();
                let change = if removed { Skill::Remove { name } } else { Skill::Update { name, preview: false } };
                let changed = ask(&starting, &CallerContext::operator(), Request::Skill { tree_id: "shop".into(), scope: Scope::Project, change });
                assert!(changed.ok, "{:?}", changed.error);
            });
            as_asked(move |name| {
                if name == "olo-armada-managed"
                    && let Some(meanwhile) = meanwhile.take()
                {
                    meanwhile();
                }
            });
            let mut args = vec!["codex".into()];
            eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut args).unwrap();
            as_asked(|_| {});
            assert_eq!(args.len(), if removed { 1 } else { 3 });
            if fs::read_dir(links).unwrap().count() > 0 {
                left.push(if removed { "removed" } else { "changed" });
            }
        }
        assert!(left.is_empty(), "the link of a skill since {left:?} was left");
    }

    #[test]
    fn stalled_skill_reads_leave_other_codex_homes_free_to_start() {
        use crate::folder_brings::Held;
        let mut blocked = vec![];
        for during in ["link", "import", "update"] {
            let (eng, dir) = two_projects();
            let mut agent = another_projects_skill(&eng, &dir);
            agent.manifest.tree_id = "shop".into();
            let work = dir.join("shop");
            let home = dir.join("account");
            let other = dir.join("other");
            let links = home.join("skills/olo-armada-managed");
            fs::create_dir_all(&links).unwrap();
            let source = work.join("source");
            fs::write(source.join("SKILL.md"), "Read the final").unwrap();
            let pause = fs::canonicalize(if during == "link" { &links } else { &source }).unwrap();
            let request = |change| Request::Skill { tree_id: "shop".into(), scope: Scope::Project, change };
            let start = |account: &Path| eng.managed_skills(&agent, &Held::open(&work).unwrap(), [account, account], None, Path::new(""), &mut vec!["codex".into()]).is_ok();
            let send = |change| ask(&eng, &CallerContext::operator(), request(change)).ok;
            let (asked, paused) = mpsc::channel();
            let (release, wait) = mpsc::channel::<()>();
            let (done, completed) = mpsc::channel();
            std::thread::scope(|scope| {
                let stalled = scope.spawn(move || {
                    BEFORE_SKILL_LIST.set(Some(Box::new(move |path| {
                        if fs::canonicalize(path).is_ok_and(|p| p == pause) {
                            let _ = asked.send(());
                            assert_ne!(wait.recv_timeout(Duration::from_secs(30)), Err(mpsc::RecvTimeoutError::Timeout), "skill read was never released");
                        }
                    })));
                    match during {
                        "link" => start(&home),
                        "import" => send(Skill::Import { name: "drafts".into(), source: "source".into(), harnesses: vec![CliKind::Codex], preview: false }),
                        _ => send(Skill::Update { name: "notes".into(), preview: false }),
                    }
                });
                paused.recv_timeout(Duration::from_secs(5)).expect("no directory read to hold");
                let second = scope.spawn(move || {
                    assert!(start(&other));
                    assert!(fs::read_dir(other.join("skills/olo-armada-managed")).unwrap().flatten().any(|item| item.path().join("SKILL.md").is_file()));
                    // A delayed link or update must not bring a removed skill back.
                    if during != "import" {
                        assert!(send(Skill::Remove { name: "notes".into() }));
                    }
                    done.send(()).unwrap();
                });
                let ran = completed.recv_timeout(Duration::from_secs(5)).is_ok();
                assert!(!stalled.is_finished());
                drop(release);
                let accepted = stalled.join().unwrap();
                second.join().unwrap();
                if ran {
                    assert_eq!(accepted, during != "update");
                    if during == "link" {
                        assert_eq!(fs::read_dir(&links).unwrap().count(), 0);
                    }
                } else {
                    blocked.push(during);
                }
            });
        }
        assert!(blocked.is_empty(), "another home waited for {blocked:?}");
    }

    /// A Codex start whose folder doesn't answer (a mount that stalled) keeps no other agent
    /// from starting: as its home in that folder is looked in for skills, or the project's
    /// settings for rules about one it isn't to use. With neither, that folder is asked nothing.
    /// (It had the lock on every agent's skills.)
    #[test]
    fn a_folder_that_doesnt_answer_as_skills_are_looked_for_holds_up_its_own_start_alone() {
        use crate::folder_brings::{Held, tests::as_asked};
        let (eng, dir) = two_projects();
        let local = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        let stalls = dir.join("stalls");
        fs::create_dir(&stalls).unwrap();
        let codex = eng.db.get_agent("website", "qa").unwrap();
        for (other, home, skill, stalls_at) in [("b-2", dir.join("account"), false, ".."), ("b-3", stalls.join("codex-home"), false, "codex-home"), ("b-4", dir.join("account"), true, ".codex")] {
            if skill {
                another_projects_skill(&eng, &dir);
            }
            let (asked, stalled) = mpsc::channel();
            let (answer, answers) = mpsc::channel::<()>();
            let (starting, codex, stalls) = (eng.clone(), codex.clone(), stalls.clone());
            let start = std::thread::spawn(move || {
                let held = Held::open(&stalls).unwrap();
                as_asked(move |name| {
                    if name == stalls_at {
                        let _ = asked.send(());
                        let _ = answers.recv();
                    }
                });
                starting.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut vec!["codex".into()])
            });
            // (It pauses there, or ends without: one that did neither yet says nothing.)
            let seen = stalled.recv_timeout(Duration::from_secs(75));
            assert_ne!(seen, Err(mpsc::RecvTimeoutError::Timeout), "{other}: its start neither paused nor ended");
            let paused = seen.is_ok();
            assert_eq!(paused, other != "b-2", "{other}: whether {stalls_at} was looked up");
            let (started, starts) = mpsc::channel();
            let (eng2, local2) = (eng.clone(), local.clone());
            let claude = std::thread::spawn(move || {
                started_argv(&eng2, other, CliKind::Claude, &local2, |_| {});
                let _ = started.send(());
            });
            let ran = starts.recv_timeout(Duration::from_secs(30));
            assert!(!paused || !start.is_finished(), "{other}: the lookup didn't stay paused");
            drop(answer);
            start.join().unwrap().unwrap();
            claude.join().unwrap();
            assert!(ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id: "site".into(), handle: other.into(), tree_subtree: false }).ok);
            ran.unwrap_or_else(|_| panic!("{other} waited for a folder that isn't its own"));
        }
    }

    /// What a Codex start does for each folder above its own is the same however deep that is,
    /// with a link near the top of its path, a `..` after each folder in it, or neither: the
    /// names it looks up, and how often it goes over a path. (Each folder above was found again
    /// from the bottom: 40,000 opened for 200. By a link, each was gone to again from there, a
    /// name at a time. For each by `..`, every other was gone through.)
    #[test]
    fn a_codex_start_does_a_little_for_each_folder_above_its_own() {
        use crate::folder_brings::{
            By, Held,
            tests::{as_asked, gone_over},
        };
        use crate::harness::{CodexAccount, codex_picker_keys_in_start};
        let (eng, dir) = two_projects();
        let mut codex = another_projects_skill(&eng, &dir);
        let home = dir.join("account");
        fs::create_dir_all(dir.join("actual").join("d/".repeat(200))).unwrap();
        symlink("actual", dir.join("link")).unwrap();
        for (top, each) in [("actual", "d/"), ("link", "d/"), ("actual", "d/../")] {
            let deep = dir.join(top).join(each.repeat(200));
            codex.manifest.cwd = deep.display().to_string();
            let held = Held::open(&deep).unwrap();
            let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = looks.clone();
            as_asked(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
            });
            let done = || (looks.swap(0, Ordering::Relaxed), gone_over());
            done();
            let account = CodexAccount::in_start(&held, By::Run, &home);
            codex_picker_keys_in_start(&codex.manifest, &home, &account, &held);
            let keys = done();
            let mut args = vec!["codex".into()];
            eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut args).unwrap();
            assert_eq!(args.len(), 3);
            let (folders, path) = (deep.components().count(), deep.as_os_str().len());
            for (looks, (turns, bytes)) in [keys, done()] {
                // (Each folder above is found by the turns: with none counted, nor are their bytes.)
                assert!(turns >= folders, "by {top}/{each}: {turns} turns, for {folders} folders");
                assert!(looks <= 6 * folders && bytes <= 12 * folders * path, "by {top}/{each}: {looks} names, {bytes} bytes of paths, for {folders} folders and a path of {path}");
            }
        }
    }

    /// A Codex start keeps nothing of the settings above its folder but their rules for skills,
    /// in Codex's order: the project's nearest last. (It kept every file whole until the last
    /// was read.)
    #[test]
    #[ignore = "live: measures the memory of a process of its own"]
    fn a_codex_start_keeps_only_the_skill_rules_of_the_settings_above_it() {
        use crate::folder_brings::Held;
        if isolated_pool("managed_integration_tests::a_codex_start_keeps_only_the_skill_rules_of_the_settings_above_it", &["settings"]).is_none() {
            return;
        }
        let (eng, dir) = two_projects();
        let codex = another_projects_skill(&eng, &dir);
        let deep = dir.join("d/".repeat(40));
        fs::create_dir_all(&deep).unwrap();
        for (n, folder) in deep.ancestors().take(40).enumerate() {
            fs::create_dir(folder.join(".codex")).unwrap();
            let settings = format!("note = '{}'\n[[skills.config]]\nname = 'rule-{n:02}'\nenabled = true\n", "x".repeat(1 << 20));
            fs::write(folder.join(".codex/config.toml"), settings).unwrap();
        }
        let held = Held::open(&deep).unwrap();
        let most = || {
            let status = fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).unwrap();
            line.trim().trim_end_matches(" kB").parse::<usize>().unwrap()
        };
        // (The most it has had in memory, from now on.)
        fs::write("/proc/self/clear_refs", "5").unwrap();
        let before = most();
        let (home, mut args) = (dir.join("account"), vec!["codex".into()]);
        eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut args).unwrap();
        let grew = most() - before;
        let rules: Vec<_> = args[2].match_indices("rule-").map(|(at, _)| args[2][at + 5..at + 7].parse::<usize>().unwrap()).collect();
        assert_eq!(rules, (0..40).rev().collect::<Vec<_>>());
        assert!(grew < 20 << 10, "{grew} kB more for 40 files of 1 MB each");
    }

    /// A project reached by as many links as a path can go by, in a folder that is Codex's
    /// home: its own rules for skills are kept, though its settings are a link too. (The way
    /// to it was gone again from that home, one link too many, and the start refused.)
    #[test]
    fn a_projects_skill_rules_are_kept_in_codexs_home_by_forty_links() {
        use crate::folder_brings::Held;
        let (eng, dir) = two_projects();
        let codex = another_projects_skill(&eng, &dir);
        let home = dir.join("account");
        fs::create_dir_all(home.join("work/.codex")).unwrap();
        fs::write(home.join("work/rules.toml"), "[[skills.config]]\nname = 'ours'\nenabled = true\n").unwrap();
        symlink("../rules.toml", home.join("work/.codex/config.toml")).unwrap();
        symlink("work", home.join("1")).unwrap();
        for n in 2..=40 {
            symlink((n - 1).to_string(), home.join(n.to_string())).unwrap();
        }
        let held = Held::open(&home.join("40")).unwrap();
        let mut args = vec!["codex".into()];
        eng.managed_skills(&codex, &held, [&home, &home], None, Path::new(""), &mut args).unwrap();
        assert!(args[2].starts_with("skills.config=") && args[2].contains("ours"), "{args:?}");
    }

    #[test]
    fn an_existing_otalk_import_remains_manageable() {
        let (eng, dir) = two_projects();
        let who = CallerContext::operator();
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Project instructions").unwrap();
        let run = |change| ask(&eng, &who, Request::Skill { scope: Scope::Project, tree_id: "website".into(), change });
        let import = |name: &str| Skill::Import { name: name.into(), source: source.display().to_string(), harnesses: vec![CliKind::Claude], preview: false };

        // Recreate an entry imported before Olo started shipping otalk.
        let Some(ResponseData::ManagedSkills(mut saved)) = run(import("previous")).data else { panic!() };
        let mut row = saved.skills.pop().unwrap();
        let folder = Path::new(&row.copies[0].folder);
        fs::rename(folder.join(&row.name), folder.join("otalk")).unwrap();
        row.name = "otalk".into();
        eng.db.save_integration(&row.id, &row.projects, "skill", &row.name, Some(&row)).unwrap();

        let show = || {
            let Some(ResponseData::ManagedSkills(value)) = run(Skill::Show { name: "otalk".into() }).data else { panic!() };
            value.preview.unwrap()
        };
        assert_eq!(show(), "Project instructions");
        fs::write(source.join("SKILL.md"), "Revised instructions").unwrap();
        assert!(run(Skill::Update { name: "otalk".into(), preview: false }).ok);
        assert_eq!(show(), "Revised instructions");
        assert!(run(Skill::Remove { name: "otalk".into() }).ok);
        assert!(!run(import("otalk")).ok);
    }

    #[test]
    fn migration_only_retires_unchanged_untracked_copies() {
        let (eng, dir) = two_projects();
        let who = CallerContext::operator();
        let root = dir.join("repo");
        let repo = git2::Repository::init(&root).unwrap();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "original").unwrap();
        eng.db.update_tree("website", |t| t.root_cwd = root.display().to_string()).unwrap();
        let legacy = rusqlite::Connection::open(dir.join("state/armada.db")).unwrap();
        for name in ["plain", "tracked", "modified"] {
            let import = Skill::Import { name: name.into(), source: "source".into(), harnesses: vec![CliKind::Claude], preview: true };
            let req = Request::Skill { scope: Scope::Project, tree_id: "website".into(), change: import };
            let Some(ResponseData::ManagedSkills(mut reply)) = ask(&eng, &who, req).data else { panic!() };
            let mut row = reply.skills.pop().unwrap();
            let old = root.join(".claude/skills");
            row.copies[0].folder = old.display().to_string();
            fs::create_dir_all(old.join(name)).unwrap();
            let file = old.join(name).join("SKILL.md");
            fs::write(&file, if name == "modified" { "local" } else { "original" }).unwrap();
            if name == "tracked" {
                let mut index = repo.index().unwrap();
                index.add_path(file.strip_prefix(&root).unwrap()).unwrap();
                index.write().unwrap();
            }
            let mut original = serde_json::to_value(row).unwrap();
            original.as_object_mut().unwrap().remove("projects");
            legacy.execute("INSERT INTO integrations VALUES ('website','skill',?1,?2)", rusqlite::params![name, original.to_string()]).unwrap();
        }
        drop(legacy);
        drop(eng);
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        eng.migrate_skills().unwrap();
        assert!(!root.join(".claude/skills/plain").exists());
        assert_eq!(fs::read_to_string(root.join(".claude/skills/modified/SKILL.md")).unwrap(), "local");
        assert!(root.join(".claude/skills/tracked/SKILL.md").exists());
        let req = Request::Skill { scope: Scope::Project, tree_id: "website".into(), change: Skill::Show { name: "plain".into() } };
        let Some(ResponseData::ManagedSkills(reply)) = ask(&eng, &who, req).data else { panic!() };
        assert_eq!(reply.skills[0].projects, ["website"]);
        assert_eq!(reply.preview.as_deref(), Some("original"));
    }

    #[test]
    fn a_shared_server_checks_every_vault_before_saving() {
        let (eng, _dir) = two_projects();
        let who = CallerContext::operator();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let new = |tree| {
            let value = if tree == "website" { "fictional-secret-value" } else { "shop-example" };
            vault_add(&eng, &who, tree, "demo", vec![vault_field("password", value)]).unwrap()
        };
        let website = new("website");
        let shop = new("shop");
        let apply = |item: String| {
            let binding =
                Binding { item_id: String::new(), field: String::new(), by_project: [("website".into(), (website.clone(), "password".into())), ("shop".into(), (item, "password".into()))].into() };
            let auth = Auth::VaultHeader { header: "X-Demo".into(), binding };
            let req = request(add("demo", Transport::Http { url: url.clone(), auth }));
            ask(&eng, &who, Selection::Projects(vec!["website".into(), "shop".into()]).request(req))
        };
        assert!(!apply(website.clone()).ok);
        assert!(apply(shop).ok);
        let server = http_fixture(listener, 3);
        let Some(ResponseData::McpServers(report)) = ask(&eng, &who, request(Mcp::Test { name: "demo".into() })).data else { panic!() };
        assert!(matches!(report.managed[0].status, Status::Ready { tools: 1 }));
        server.join().unwrap();
        let Some(ResponseData::McpServers(list)) = ask(&eng, &who, Request::Mcp { tree_id: "shop".into(), scope: Scope::Project, change: Mcp::List }).data else { panic!() };
        assert_eq!(list.managed[0].projects, ["shop", "website"]);
        assert!(matches!(list.managed[0].status, Status::Untested));
        assert!(!ask(&eng, &who, request(Mcp::Remove { name: "demo".into() })).ok);
    }

    fn http_fixture(listener: TcpListener, requests: usize) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for (i, method) in ["initialize", "notifications/initialized", "tools/list"].into_iter().take(requests).enumerate() {
                let mut conn = BufReader::new(listener.accept().unwrap().0);
                let mut header = String::new();
                while !header.ends_with("\r\n\r\n") {
                    assert!(conn.read_line(&mut header).unwrap() > 0);
                }
                assert!(header.to_lowercase().contains("x-demo: fictional-secret-value"));
                if i > 0 {
                    assert!(header.to_lowercase().contains("mcp-session-id: demo"));
                }
                let n = header.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                let mut bytes = vec![0; n];
                conn.read_exact(&mut bytes).unwrap();
                let req: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(req["method"], method);
                let (code, body) = match i {
                    0 => (200, r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{}},"protocolVersion":"2025-03-26"}}"#),
                    1 => (202, ""),
                    _ => (200, r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"fictional-secret-value"}]}}"#),
                };
                write!(conn.get_mut(), "HTTP/1.1 {code} OK\r\nConnection: close\r\nContent-Type: application/json\r\nMcp-Session-Id: demo\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        })
    }

    #[test]
    fn an_open_http_pipe_drops_the_next_request_after_revocation_or_a_server_change() {
        use std::os::unix::net::UnixStream;
        let (eng, _dir) = two_projects();
        let who = CallerContext::operator();
        let caller = agent_caller(&eng, "website", "qa");
        let item = vault_add(&eng, &who, "website", "Demo", vec![vault_field("password", "fictional-secret-value")]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/demo", listener.local_addr().unwrap());
        for name in ["disable", "edit", "remove", "revoke"] {
            let binding = Binding { item_id: item.clone(), field: "password".into(), by_project: Default::default() };
            let transport = Transport::Http { url: url.clone(), auth: Auth::VaultHeader { header: "X-Demo".into(), binding } };
            let Some(ResponseData::McpServers(rows)) = ask(&eng, &who, request(add(name, transport.clone()))).data else { panic!() };
            let (mut client, daemon) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let first = http_fixture(listener.try_clone().unwrap(), 1);
            let engine = eng.clone();
            let principal = caller.principal.clone();
            let relay = std::thread::spawn(move || crate::endpoints::serve_rpc(&engine, daemon, principal, false));
            writeln!(client, "MCP_PIPE {}", rows.managed[0].revision).unwrap();
            client.write_all(b"{\"id\":1,\"method\":\"initialize\"}\n").unwrap();
            let mut client = BufReader::new(client);
            let mut reply = String::new();
            client.read_line(&mut reply).unwrap();
            assert!(reply.contains("protocolVersion"));
            first.join().unwrap();
            let change = match name {
                "disable" => request(Mcp::Disable { name: name.into(), harnesses: vec![CliKind::Codex] }),
                "edit" => request(Mcp::Edit { name: name.into(), transport, harnesses: vec![CliKind::Codex] }),
                "remove" => request(Mcp::Remove { name: name.into() }),
                _ => Request::VaultRemove { tree_id: "website".into(), item_id: item.clone() },
            };
            assert!(ask(&eng, &who, change).ok);
            client.get_mut().write_all(b"{\"id\":2,\"method\":\"tools/list\"}\n").unwrap();
            assert_eq!(client.read_line(&mut reply).unwrap(), 0, "{name}");
            relay.join().unwrap();
            listener.set_nonblocking(true).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            listener.set_nonblocking(false).unwrap();
        }
    }

    #[test]
    fn a_probe_never_calls_a_tool_or_reports_a_servers_echo_of_a_vault_field() {
        let (eng, _home) = two_projects();
        let dir = utf8_dir();
        eng.db.update_tree("website", |t| t.root_cwd = dir.display().to_string()).unwrap();
        let who = CallerContext::operator();
        const SECRET: &str = "fictional-secret-value";
        let item = vault_add(&eng, &who, "website", "Demo", vec![vault_field("password", SECRET)]).unwrap();
        let binding = Binding { item_id: item.clone(), field: "password".into(), by_project: Default::default() };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let http = Transport::Http { url, auth: Auth::VaultHeader { header: "X-Demo".into(), binding: binding.clone() } };
        assert!(!ask(&eng, &who, Request::Mcp { tree_id: "website".into(), scope: Scope::Host, change: add("demo", http.clone()) }).ok);
        assert!(ask(&eng, &who, request(add("http", http))).ok);
        let server = http_fixture(listener, 3);
        let script = dir.join("server");
        fs::write(
            &script,
            r#"read -r init
case "$init" in *initialize*) ;; *) exit 1 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{}}}'
read -r ack
read -r tools
case "$ack $tools" in *notifications/initialized*tools/list*) ;; *) exit 1 ;; esac
test -n "$DEMO" || exit 1
printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"%s"}]}}\n' "$DEMO"
"#,
        )
        .unwrap();
        let stdio = Transport::Stdio { command: "/bin/sh".into(), args: vec![script.display().to_string()], env_bindings: BTreeMap::from([("DEMO".into(), binding)]) };
        assert!(ask(&eng, &who, request(add("stdio", stdio))).ok);
        for name in ["http", "stdio"] {
            let reply = ask(&eng, &who, request(Mcp::Test { name: name.into() }));
            assert!(!serde_json::to_string(&reply).unwrap().contains(SECRET));
            let Some(ResponseData::McpServers(rows)) = reply.data else { panic!("{:?}", reply.error) };
            assert!(matches!(rows.managed[0].status, Status::Ready { tools: 1 }), "{rows:?}");
        }
        server.join().unwrap();
        *eng.agent_init.lock().unwrap() = Some(dir.join("fake"));
        let mut argv = vec!["codex".into()];
        let agent = eng.db.update_agent("website", "qa", |a| a.manifest.cwd = dir.display().to_string()).unwrap();
        eng.managed_servers(&agent, &Launch::only(&dir.join("socket")), &mut argv).unwrap();
        assert!(!argv.join(" ").contains(SECRET));
        assert!(argv.join(" ").contains("mcp-pipe"));
        // Use the revision from the actual launch, on the run's RPC path.
        let settings: toml::Table = argv.iter().find(|s| s.starts_with("mcp_servers=")).unwrap().parse().unwrap();
        let table = settings["mcp_servers"].as_table().unwrap();
        let revision = table.iter().find(|(k, _)| k.starts_with("olo_stdio_")).unwrap().1["args"][2].as_str().unwrap();
        let connect = |tree, handle| {
            use std::os::unix::net::UnixStream;
            let caller = agent_caller(&eng, tree, handle);
            let (mut client, daemon) = UnixStream::pair().unwrap();
            writeln!(client, "MCP_PIPE {revision}").unwrap();
            client
                .write_all(
                    br#"{"id":1,"method":"initialize"}
{"method":"notifications/initialized"}
{"id":2,"method":"tools/list"}
"#,
                )
                .unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            crate::endpoints::serve_rpc(&eng, daemon, caller.principal, false);
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            reply
        };
        assert!(connect("shop", "clerk").is_empty());
        let reply = connect("website", "qa");
        assert_eq!(reply.lines().count(), 1);
        assert!(reply.contains("protocolVersion") && !reply.contains(SECRET));
        assert!(ask(&eng, &who, Request::VaultRemove { tree_id: "website".into(), item_id: item }).ok);
        assert!(connect("website", "qa").is_empty());
        assert!(!ask(&eng, &who, request(Mcp::Test { name: "stdio".into() })).ok);
        let (_, why) = eng.managed_servers(&agent, &Launch::only(&dir.join("socket")), &mut argv).unwrap_err();
        assert!(why.contains("“http”") && !why.contains(SECRET));
    }

    /// An app from before Antigravity and Pi could be ticked shows only Claude Code and
    /// Codex, so its edit of a server keeps the programs it couldn't show. A current app's
    /// edit sets them all.
    #[test]
    fn an_older_apps_edit_keeps_a_servers_antigravity_and_pi() {
        let (eng, _dir) = two_projects();
        let current = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..CallerContext::operator() };
        let older = CallerContext { wire: Some(olo_armada_proto::MCP_PROGRAMS_WIRE - 1), ..CallerContext::operator() };
        let http = Transport::Http { url: "https://docs.example/mcp".into(), auth: Auth::None };
        let all = vec![CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi];
        assert!(ask(&eng, &current, request(Mcp::Add { name: "docs".into(), transport: http.clone(), harnesses: all })).ok);
        let edit = |who: &CallerContext, harnesses| {
            assert!(ask(&eng, who, request(Mcp::Edit { name: "docs".into(), transport: http.clone(), harnesses })).ok);
            let Some(ResponseData::McpServers(rows)) = ask(&eng, who, request(Mcp::Show { name: "docs".into() })).data else { panic!() };
            rows.managed[0].harnesses.clone()
        };
        assert_eq!(edit(&older, vec![CliKind::Codex]), [CliKind::Codex, CliKind::Antigravity, CliKind::Pi]);
        assert_eq!(edit(&current, vec![CliKind::Pi]), [CliKind::Pi]);
    }

    /// Enabling or disabling a server for something that isn't one of the four programs is
    /// refused whole: the server keeps its programs, and its revision, which a sign-in or a
    /// running bridge of another program holds.
    #[test]
    fn a_change_that_names_no_program_leaves_the_server_as_it_was() {
        let (eng, _dir) = two_projects();
        let who = CallerContext::operator();
        let transport = Transport::Http { url: "https://docs.example/mcp".into(), auth: Auth::None };
        let both = vec![CliKind::Codex, CliKind::Pi];
        assert!(ask(&eng, &who, request(Mcp::Add { name: "docs".into(), transport, harnesses: both.clone() })).ok);
        let read = || {
            let Some(ResponseData::McpServers(rows)) = ask(&eng, &who, request(Mcp::Show { name: "docs".into() })).data else { panic!() };
            (rows.managed[0].harnesses.clone(), rows.managed[0].revision.clone())
        };
        let before = read();
        assert_eq!(before.0, both);
        for harnesses in [vec![CliKind::Command], vec![CliKind::Pi, CliKind::Command]] {
            for change in [Mcp::Disable { name: "docs".into(), harnesses: harnesses.clone() }, Mcp::Enable { name: "docs".into(), harnesses }] {
                let said = format!("{change:?}");
                assert!(!ask(&eng, &who, request(change)).ok, "{said}");
                assert_eq!(read(), before, "{said}");
            }
        }
    }

    /// The word after `flag` each time it stands in `argv`.
    fn given(argv: &[String], flag: &str) -> Vec<String> {
        argv.windows(2).filter(|pair| pair[0] == flag).map(|pair| pair[1].clone()).collect()
    }

    /// `handle` of project `site`, started in `work` with [`started_argv`], stopped and
    /// started again: this start's argv.
    fn started_again(eng: &Arc<ArmadaEngine>, handle: &str, work: &Path) -> Vec<String> {
        let who = CallerContext::operator();
        assert!(ask(eng, &who, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false }).ok);
        let env = work.join(format!("{handle}.env"));
        fs::remove_file(&env).unwrap();
        let started = ask(eng, &who, Request::AgentStart { tree_id: "site".into(), handle: handle.into() });
        assert!(started.ok, "{:?}", started.error);
        until("it never started again", 75, &|| fs::read_to_string(&env).is_ok_and(|e| e.contains("OLO_ARMADA_AGENT=")));
        fs::read_to_string(work.join(format!("{handle}.argv"))).unwrap().lines().map(str::to_owned).collect()
    }

    /// `ag`, an Antigravity with one managed server, started in the folder given: its argv.
    fn antigravity_with_a_server() -> (Arc<ArmadaEngine>, TestDir, PathBuf, Vec<String>) {
        let (eng, dir) = test_engine_in(utf8_dir());
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Antigravity);
        let change = Mcp::Add { name: "docs".into(), transport: Transport::Http { url: "https://docs.example/mcp".into(), auth: Auth::None }, harnesses: vec![CliKind::Antigravity] };
        assert!(ask(&eng, &CallerContext::operator(), Request::Mcp { tree_id: "site".into(), scope: Scope::Project, change }).ok);
        let argv = started_argv(&eng, "ag", CliKind::Antigravity, &work, |_| {});
        (eng, dir, work, argv)
    }

    /// Antigravity gets its servers and its skills at one start, each in a folder of the
    /// run's, by one file of settings that trusts the servers' alone beside the agent's own.
    /// Both go with the run.
    #[test]
    fn antigravity_gets_its_servers_and_its_skills_at_one_start() {
        let (eng, _dir, work, _) = antigravity_with_a_server();
        let who = CallerContext::operator();
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "Read the draft").unwrap();
        let change = Skill::Import { name: "notes".into(), source: source.display().to_string(), harnesses: vec![CliKind::Antigravity], preview: false };
        assert!(ask(&eng, &who, Request::Skill { tree_id: "site".into(), scope: Scope::Project, change }).ok);
        let argv = started_again(&eng, "ag", &work);
        let folders: Vec<PathBuf> = given(&argv, "--add-dir").into_iter().map(PathBuf::from).collect();
        let [_rules, servers, skills] = &folders[..] else { panic!("{folders:?}") };
        assert!(fs::read_to_string(servers.join(".agents/plugins/olo-armada-mcp/mcp_config.json")).unwrap().contains("https://docs.example/mcp"));
        assert_eq!(fs::read_to_string(skills.join(".agents/skills/notes/SKILL.md")).unwrap(), "Read the draft");
        let settings = given(&argv, "--settings");
        assert_eq!(settings.len(), 1);
        let said: serde_json::Value = serde_json::from_str(&fs::read_to_string(&settings[0]).unwrap()).unwrap();
        assert_eq!(said, serde_json::json!({ "trustedWorkspaces": [work, servers] }));
        assert!(ask(&eng, &who, Request::AgentStop { tree_id: "site".into(), handle: "ag".into(), tree_subtree: false }).ok);
        until("the run's folders are still there", 75, &|| !servers.exists() && !skills.exists());
    }

    /// An agent may keep plugins of its own in its rules folder, one with the name of
    /// Armada's too. Starts with and without servers go ahead and leave them as they were.
    #[test]
    fn a_plugin_in_the_rules_folder_is_never_armadas_to_change() {
        let (eng, _dir, work, argv) = antigravity_with_a_server();
        let theirs = PathBuf::from(&given(&argv, "--add-dir")[0]).join(".agents/plugins/olo-armada-mcp");
        fs::create_dir_all(&theirs).unwrap();
        let files = [".olo-armada", "plugin.json", "mcp_config.json", "keep"].map(|name| theirs.join(name));
        for file in &files {
            fs::write(file, if file.ends_with(".olo-armada") { "" } else { "theirs" }).unwrap();
        }
        let read = || files.each_ref().map(|file| fs::read_to_string(file).ok());
        let before = read();
        for servers in [true, false] {
            if !servers {
                let change = Mcp::Disable { name: "docs".into(), harnesses: vec![CliKind::Antigravity] };
                assert!(ask(&eng, &CallerContext::operator(), Request::Mcp { tree_id: "site".into(), scope: Scope::Project, change }).ok);
            }
            assert_eq!(given(&started_again(&eng, "ag", &work), "--add-dir").len(), 1 + usize::from(servers));
            assert_eq!(read(), before, "servers: {servers}");
            assert_eq!(fs::read_dir(&theirs).unwrap().count(), files.len(), "servers: {servers}");
        }
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id: "site".into(), handle: "ag".into(), tree_subtree: false }).ok);
    }

    /// The switch for the account's MCP servers says it changes nothing for Pi, and nothing
    /// is what it changes: a later harness doesn't take up what was asked of Pi. The rest of
    /// the same request is done.
    #[test]
    fn a_switch_that_changes_nothing_for_pi_is_not_kept_for_the_harness_after_it() {
        use olo_armada_proto::harness_change::{HarnessChoice, HarnessEffort};
        let (eng, dir) = test_engine_in(utf8_dir());
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Codex);
        fake_harness(&eng, &dir, CliKind::Pi);
        project(&eng, "site");
        let who = person("kim");
        for (handle, was, next) in [("a", false, CliKind::Claude), ("b", false, CliKind::Codex), ("c", true, CliKind::Claude)] {
            let mut m = AgentManifest::minimal("site", handle, CliKind::Pi, work.to_string_lossy());
            m.policy.allow_token_pool = false;
            m.policy.account_mcp = was;
            m.flags = if was { vec![] } else { vec!["--no-mcp".into()] };
            assert!(ask(&eng, &who, Request::AgentUpsert { manifest: m, start_now: false }).ok);
            let switch = Request::AgentSetAssist {
                tree_id: "site".into(),
                handle: handle.into(),
                auto_approve: None,
                keep_going: Some(true),
                full_permissions: None,
                keep_going_message: None,
                account_mcp: Some(!was),
            };
            let Some(ResponseData::Verb(answer)) = ask(&eng, &who, switch).data else { panic!("{handle}") };
            assert!(!answer.applied && answer.message.contains("changes nothing"), "{}", answer.message);
            let kept = || eng.db.get_agent("site", handle).unwrap().manifest.policy;
            assert_eq!((kept().account_mcp, kept().keep_going), (was, true), "{handle}");
            let told: Vec<String> =
                [EventKind::PersonActed, EventKind::DaemonNotice].into_iter().flat_map(|kind| events_of(&eng, kind)).filter(|e| e.handle.as_deref() == Some(handle)).map(|e| e.summary).collect();
            assert!(told.iter().any(|line| line.contains("Keep It Going")) && !told.iter().any(|line| line.contains("MCP")), "{told:?}");
            let choice = HarnessChoice { cli: next, model: Some("test-model".into()), effort: HarnessEffort::Keep };
            let reply = ask(&eng, &who, Request::AgentHarnessPreview { tree_id: "site".into(), handle: handle.into(), choice: choice.clone() });
            let Some(ResponseData::HarnessPreview(confirmed)) = reply.data else { panic!("{reply:?}") };
            let changed = ask(&eng, &who, Request::AgentHarnessChange { tree_id: "site".into(), handle: handle.into(), choice, confirmed, restart_now: false });
            assert!(changed.ok, "{:?}", changed.error);
            assert_eq!((eng.db.get_agent("site", handle).unwrap().manifest.cli, kept().account_mcp), (next, was), "{handle}");
            assert!(ask(&eng, &who, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false }).ok);
        }
    }

    /// Pi's own folder is a path a person gave, so it may have a line break in its name. What
    /// Armada says of it stays one line, and the file read is the one in that folder.
    #[test]
    fn a_line_break_in_pis_folder_never_breaks_a_line_said_of_it() {
        let (eng, dir) = test_engine_in(utf8_dir());
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Pi);
        let folder = dir.join("pi\nnext\u{2028}");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("mcp.json"), r#"{"mcpServers":{"github":{}}}"#).unwrap();
        started_argv(&eng, "pi", CliKind::Pi, &work, |m| m.flags = vec!["--agent-dir".into(), folder.to_str().unwrap().into()]);
        let started = events_of(&eng, EventKind::AgentStarted).into_iter().rfind(|e| e.handle.as_deref() == Some("pi")).unwrap().summary;
        let switch =
            Request::AgentSetAssist { tree_id: "site".into(), handle: "pi".into(), auto_approve: None, keep_going: None, full_permissions: None, keep_going_message: None, account_mcp: Some(true) };
        let Some(ResponseData::Verb(answer)) = ask(&eng, &CallerContext::operator(), switch).data else { panic!() };
        // (Its last two names: the folder of the test's own above them may have some too.)
        for said in [&started, &answer.message] {
            assert!(said.contains(r"/pi\nnext\u{2028}/mcp.json") && !said.contains(['\n', '\u{2028}']), "{said:?}");
        }
        assert!(started.contains("whatever its switch says: github"), "{started:?}");
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id: "site".into(), handle: "pi".into(), tree_subtree: false }).ok);
    }

    /// Pi with a flag that keeps it from every MCP server is never said to run the account's:
    /// not as it starts, not in the list of agents, and the switch's answer names the flag.
    #[test]
    fn a_pi_whose_flags_turn_mcp_off_is_not_said_to_run_the_accounts_servers() {
        let (eng, dir) = test_engine_in(utf8_dir());
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Pi);
        *eng.agent_init.lock().unwrap() = Some(write_fake_script(&dir, "agent-init", "#!/bin/sh\nwhile test \"$1\" != --; do shift; done\nshift\nexec \"$@\"\n"));
        fs::create_dir_all(dir.join("home/.pi/agent")).unwrap();
        fs::write(dir.join("home/.pi/agent/mcp.json"), r#"{"mcpServers":{"github":{"url":"https://github.example/mcp"}}}"#).unwrap();
        started_argv(&eng, "pi", CliKind::Pi, &work, |m| {
            m.flags = vec!["--no-mcp".into()];
            m.env_strip.push("PI_CODING_AGENT_DIR".into());
        });
        let said = events_of(&eng, EventKind::AgentStarted).into_iter().rfind(|e| e.handle.as_deref() == Some("pi")).unwrap().summary;
        assert!(!said.contains("MCP servers"), "{said}");
        for (flags, off) in [(&["--no-mcp"][..], Some("--no-mcp")), (&["--no-extensions"], Some("--no-extensions")), (&["-ne"], Some("-ne")), (&["--", "--no-mcp"], None)] {
            let agent = eng.db.update_agent("site", "pi", |a| {
                a.manifest.flags = flags.iter().map(|f| (*f).to_owned()).collect();
                a.manifest.policy.account_mcp = true;
            });
            let view = eng.view_of(&agent.unwrap());
            assert_eq!((view.account_mcp, view.account_mcp_always), (off.is_none(), off.is_none()), "{flags:?}");
            let switch = Request::AgentSetAssist {
                tree_id: "site".into(),
                handle: "pi".into(),
                auto_approve: None,
                keep_going: None,
                full_permissions: None,
                keep_going_message: None,
                account_mcp: Some(true),
            };
            let Some(ResponseData::Verb(answer)) = ask(&eng, &CallerContext::operator(), switch).data else { panic!("{flags:?}") };
            match off {
                Some(flag) => assert_eq!(answer.message, format!("the account's MCP servers switch changes nothing for `pi`: its {flag} flag keeps Pi from every MCP server")),
                None => assert!(answer.message.contains("~/.pi/agent/mcp.json"), "{}", answer.message),
            }
        }
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id: "site".into(), handle: "pi".into(), tree_subtree: false }).ok);
    }

    /// Antigravity and Pi start with the servers ticked for them, by files of the start's
    /// own, private and in its run's folder: Antigravity's a plugin in a folder trusted for
    /// that run alone, gone with it, Pi's an extension. Neither file holds a Vault value, and
    /// the account's own configuration is never written. Servers turned off for Antigravity
    /// leave its next start with no plugin. Flags that would hide the servers are refused in
    /// words, and so is a start that finds something in its files' place, which stays. Pi's
    /// start says which of the account's own servers it runs whatever its switch says.
    #[test]
    fn antigravity_and_pi_start_with_their_managed_servers_and_the_accounts_files_untouched() {
        let (eng, dir) = test_engine_in(utf8_dir());
        let work = with_fake_claude(&eng, &dir, ROADS_FAKE, Default::default(), vec![]);
        fake_harness(&eng, &dir, CliKind::Antigravity);
        fake_harness(&eng, &dir, CliKind::Pi);
        // (Every run is started through the daemon's program: this one runs what follows `--`.)
        *eng.agent_init.lock().unwrap() = Some(write_fake_script(&dir, "agent-init", "#!/bin/sh\nwhile test \"$1\" != --; do shift; done\nshift\nexec \"$@\"\n"));
        let who = CallerContext::operator();
        const SECRET: &str = "fictional-secret-value";
        let item = vault_add(&eng, &who, "site", "Demo", vec![vault_field("token", SECRET)]).unwrap();
        let binding = Binding { item_id: item, field: "token".into(), by_project: Default::default() };
        let send = |change| ask(&eng, &who, Request::Mcp { tree_id: "site".into(), scope: Scope::Project, change });
        let all = vec![CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi];
        let url = "https://docs.example/mcp";
        let stdio = Transport::Stdio { command: "/bin/sh".into(), args: vec![], env_bindings: BTreeMap::from([("TOKEN".into(), binding)]) };
        for (name, transport) in [("notes", stdio), ("docs", Transport::Http { url: url.into(), auth: Auth::None })] {
            let reply = send(Mcp::Add { name: name.into(), transport, harnesses: all.clone() });
            assert!(reply.ok, "{:?}", reply.error);
        }
        let both = |servers: &serde_json::Map<String, serde_json::Value>| {
            servers.len() == 2
                && servers.iter().any(|(k, v)| k.starts_with("olo_docs_") && *v == serde_json::json!({ "url": url }))
                && servers.iter().any(|(k, v)| k.starts_with("olo_notes_") && v["args"][0] == "mcp-pipe")
        };
        let after = |argv: &[String], flag: &str| argv[argv.iter().position(|a| a == flag).unwrap_or_else(|| panic!("no {flag}: {argv:?}")) + 1].clone();

        let argv = started_argv(&eng, "ag", CliKind::Antigravity, &work, |_| {});
        let added = given(&argv, "--add-dir");
        assert_eq!(added.len(), 2, "{argv:?}");
        let plugin = Path::new(&added[1]).join(".agents/plugins/olo-armada-mcp");
        let config = fs::read_to_string(plugin.join("mcp_config.json")).unwrap();
        assert!(!config.contains(SECRET));
        let config: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert!(both(config["mcpServers"].as_object().unwrap()), "{config}");
        assert_eq!(fs::read_to_string(plugin.join("plugin.json")).unwrap(), r#"{"name":"olo-armada-mcp"}"#);
        let trusted = |argv: &[String]| serde_json::from_str::<serde_json::Value>(&fs::read_to_string(after(argv, "--settings")).unwrap()).unwrap()["trustedWorkspaces"].clone();
        assert_eq!(trusted(&argv), serde_json::json!([work.to_string_lossy(), added[1]]));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert!(plugin.ancestors().take(4).all(|dir| mode(dir) == 0o700));
        assert!(["plugin.json", "mcp_config.json"].iter().all(|name| mode(&plugin.join(name)) == 0o600));
        let again = given(&started_again(&eng, "ag", &work), "--add-dir");
        assert!(again[0] == added[0] && again[1] != added[1], "{again:?}");
        assert!(Path::new(&again[1]).join(".agents/plugins/olo-armada-mcp/mcp_config.json").is_file() && !Path::new(&added[1]).exists());

        fs::create_dir_all(dir.join("home/.pi/agent")).unwrap();
        fs::write(dir.join("home/.pi/agent/mcp.json"), r#"{"mcpServers":{"github":{"url":"https://github.example/mcp"}}}"#).unwrap();
        let argv = started_argv(&eng, "pi", CliKind::Pi, &work, |m| m.env_strip.push("PI_CODING_AGENT_DIR".into()));
        let script = fs::read_to_string(after(&argv, "--extension")).unwrap();
        assert!(!script.contains(SECRET) && script.contains("pi.registerMcpServer(name, config)"), "{script}");
        let servers = script.lines().find_map(|l| l.strip_prefix("const servers = ")).unwrap().trim_end_matches(';');
        assert!(both(serde_json::from_str::<serde_json::Value>(servers).unwrap().as_object().unwrap()), "{servers}");
        let said = events_of(&eng, EventKind::AgentStarted).into_iter().rfind(|e| e.handle.as_deref() == Some("pi")).unwrap().summary;
        assert!(said.contains("Pi runs the MCP servers the account's ~/.pi/agent/mcp.json names, whatever its switch says: github"), "{said}");
        assert_eq!(fs::read_to_string(dir.join("home/.pi/agent/mcp.json")).unwrap(), r#"{"mcpServers":{"github":{"url":"https://github.example/mcp"}}}"#);
        assert!(!dir.join("home/.gemini").exists());

        let pi = eng.db.get_agent("site", "pi").unwrap();
        for flag in ["--no-mcp", "--no-extensions", "-ne"] {
            let (_, why) = eng.managed_servers(&pi, &Launch::only(&dir), &mut vec!["pi".into(), flag.into()]).unwrap_err();
            assert_eq!(why, format!("This Pi agent’s {flag} flag keeps it from its MCP servers. Remove the flag, or clear Pi for those servers in MCPs & Skills."));
        }
        let ag = eng.db.update_agent("site", "ag", |a| a.manifest.flags = vec!["--settings".into(), "/srv/its-own.json".into()]).unwrap();
        let (_, why) = eng.managed_servers(&ag, &Launch::only(&dir), &mut vec!["agy".into()]).unwrap_err();
        assert_eq!(why, "This Antigravity agent’s --settings flag keeps it from its MCP servers. Remove the flag, or clear Antigravity for those servers in MCPs & Skills.");
        let ag = eng.db.update_agent("site", "ag", |a| a.manifest.flags.clear()).unwrap();
        // (A path that isn't UTF-8 can't go in a program's settings: refused, never misspelt.)
        let (odd, taken) = (dir.join(std::ffi::OsStr::from_bytes(b"odd-\xff")), dir.join("taken"));
        fs::create_dir(&odd).unwrap();
        fs::create_dir(&taken).unwrap();
        fs::write(taken.join("mcp"), "theirs").unwrap();
        fs::write(taken.join("olo-armada-mcp.mjs"), "theirs").unwrap();
        let here = dir.as_path();
        for (agent, socket, run, said) in [
            (&ag, here, odd.as_path(), "Antigravity wouldn’t load its MCP servers"),
            (&ag, here, taken.as_path(), "Antigravity wouldn’t load its MCP servers"),
            (&pi, here, odd.as_path(), "Pi can’t get its MCP servers"),
            (&pi, here, taken.as_path(), "Pi can’t get its MCP servers"),
            (&pi, odd.as_path(), taken.as_path(), "The MCP relay is unavailable"),
        ] {
            let mut argv = vec!["program".to_owned()];
            let (_, why) = eng.managed_servers(agent, &Launch { socket, run }, &mut argv).unwrap_err();
            assert!(why.contains(said), "{why}");
            assert!(argv.len() == 1 && fs::read_dir(&odd).unwrap().next().is_none(), "{said}: {argv:?}");
        }
        assert!(["mcp", "olo-armada-mcp.mjs"].iter().all(|name| fs::read_to_string(taken.join(name)).unwrap() == "theirs"));

        for name in ["notes", "docs"] {
            assert!(send(Mcp::Disable { name: name.into(), harnesses: vec![CliKind::Antigravity] }).ok);
        }
        let argv = started_again(&eng, "ag", &work);
        assert_eq!(given(&argv, "--add-dir"), added[..1]);
        assert!(!Path::new(&again[1]).exists());
        assert_eq!(trusted(&argv), serde_json::json!([work.to_string_lossy()]));
        for handle in ["ag", "pi"] {
            assert!(ask(&eng, &who, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false }).ok);
        }
    }
}
