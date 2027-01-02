//! Run an experimental native app or manage source in a single profile.

mod activation;
mod art;
mod broker;
mod bundled;
mod context;
mod desktop;
mod documents;
mod editor;
mod exchange;
mod host;
mod launcher;
mod new_app;
mod new_window;
mod offers;
mod parcel;
mod permission;
mod preview;
mod profile;
mod rex;
mod sharing;
mod startup;
mod terminal;
mod wire;

use anyhow::{Context, Result, bail, ensure};
use otalk_package::{Draft, Layer, Package};
use profile::Profile;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::Path;

const HELP: &str = "\
[--profile /absolute/path] COMMAND

  version                     Show host, language, storage and protocol versions
  bundled APP                 Open an app from Deskbar’s OTalk Apps menu
  bundled rex LINK|FOLDER     Open Rex at a link or folder. Install it first if needed.
  init atlas|rae|blank|large  Make a new sample profile (requires --profile)
  demo SAMPLE APP             Prepare a new sample profile and open its window
  demo NAME [--no-open]       Install a standalone demo in a new profile
                              Use --no-open to skip opening its window
  rex inventory               List sessions and actions in the open Rex workspace
  rex commands                Inspect local command declarations for the connected server
  rex keymap                  Inspect shortcuts, including your own arguments
  rex perform                 Read one local Rex intent as JSON from standard input
  document APP [--window ID]  Read one JSON request on stdin. Reads and each kind of edit have separate permissions.
  open rex --quick-terminal   Show or hide the pinned local terminal
  open rex /path/to/folder    Open a local folder in the installed client
  provider-demo planner|availability   Use synthetic records
  probe APP [--safe]          Render once without returning any record values
  open APP [--safe] [--private] [--new-window] [--file /path] [--timings]
  open compare --file /left --file /right   Compare two files or folders
  new-app [ID]                Ask Claude Code to build an app or resume a draft
  new-apps | review-app ID    List drafts or inspect a checked submission
  discard-app ID             Retire a new app request and keep its source
  preview-app ID | submit-app ID    Check or submit source in a draft profile
  register APP | unregister APP       Add or remove a Deskbar launcher
  list | status APP | history APP | diagnose APP | repair APP [ORIGINAL_PACKAGE]
  acknowledge-start APP SERIAL    Clear a startup receipt after checking the result
  compare-update PATH [CHOICES_JSON]  Compare before updating
  create NAME PUBLISHER DIR   Write editable source and a check
  samples DIR                 Copy the built-in source and example layers
  open-package [FILE]         Inspect or save a copy using native file panels
  send-preview FILE | try-package FILE SHA256
  adopt-feature APP FILE SHA256 | apply-feature APP DRAFT BASE
  inspect PATH | pack DIR FILE | install PATH | update PATH [CHOICES_JSON]
  measure APP LAYER           Time the checked activation of a layer
  watch APP [--apply [--timings]]
                              Check saves, apply passing drafts and optionally report times
  check APP | check-source PATH | preview APP [LAYER_PATH]
  compare APP DRAFT | effects SCREEN | stop-preview SCREEN
  preview-selected APP DRAFT FILE    Review selected fields in a private preview
  migration APP DRAFT        Try schema changes without publishing them
  plan-layer APP ACTION_JSON  Inspect dependencies and conflicts
  layer APP add PATH | enable ID | disable ID | remove ID | order ID...
  layer APP rename ID NAME | duplicate ID NEW_ID NAME
  layer APP adopt PATH CHOICES_JSON   Resolve an incoming revision
  setting APP NAME JSON       Set a value, or use null for the default
  rollback APP [REVISION] | enable APP | disable APP
  plan-removal APP            List dependents, retained data and export commands
  remove APP                  Remove registration and keep the profile’s data
  export APP FILE | export-layer APP ID FILE | export-rule APP RULE FILE
  inspect-layer PATH | pack-layer PATH FILE
  access APP                  List requested permissions without granting any
  review APP NUMBER PERIOD [LAYER|-] [CALLER]   Ask in a protected Olo window
  review-mapping APP DRAFT    Inspect one proposed lens before applying it
  inspector | records | backup FILE | restore FILE | undo-record SEQUENCE
  card NAME FILE | pair ALIAS FILE FINGERPRINT | peers | forget ALIAS
  offer FILE | send ALIAS ADDRESS FILE SHA256 | receive ALIAS ADDRESS SHA256
  inbox | received SHA256
  client                      Read versioned JSON requests, one per line
  client APP REQUEST          Draft an answer to one saved request and nothing else
  guide [TOPIC]               Use change for requests, update for conflicts, models for new apps

Use a separate profile for tests. Removing an app preserves its data and personal source.
";

// The desktop installer and the standalone archive use different names.
// Keep the commands we print on the same host that answered the request.
fn program_name() -> &'static str {
    if std::env::current_exe().is_ok_and(|path| path.file_name().is_some_and(|name| name == "olo-otalk")) { "olo-otalk" } else { "otalk" }
}

fn restarting() -> bool {
    std::env::var_os("OLO_RESTARTED").is_some() || std::env::var_os("OLO_RESTORE").is_some()
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("sandbox-init")) {
        if otalk_sandbox::worker().is_err() {
            std::process::exit(1);
        }
        return;
    }
    olo_crash::install();
    art::register();
    otalk_sandbox::enable();
    otalk_package::Registry::observe_source_owner(|root, name| {
        let records = root.join(".records");
        if records.try_exists()? {
            profile::private(&records)?;
        }
        otalk_store::Store::source_owner(&records, name)
    });
    if let Err(e) = arguments().and_then(|args| run(terminal::app_arguments(args))) {
        eprintln!("{}", json!({"ok":false,"error":format!("{e:#}")}));
        std::process::exit(1);
    }
}

fn arguments() -> Result<Vec<String>> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let at = if args.first().is_some_and(|flag| flag == "--profile") { 2 } else { 0 };
    let opening = args.get(at).is_some_and(|command| command == "open");
    args.into_iter()
        .enumerate()
        .map(|(i, arg)| match arg.into_string() {
            Ok(text) => Ok(text),
            Err(file) if opening && i >= at + 2 && Path::new(&file).is_absolute() => Ok(olo_kit::instance::file_argument(Path::new(&file))),
            Err(_) => bail!("Use UTF-8 for options and app names. Give open an absolute file path."),
        })
        .collect()
}

fn output<T: Serialize>(value: &T) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

fn opens_window(args: &[&str]) -> bool {
    match args {
        ["demo", _, "--no-open"] => false,
        ["rex", "inventory" | "commands" | "keymap" | "perform"] => true,
        ["open" | "_requested" | "bundled" | "demo" | "provider-demo" | "new-app" | "open-package" | "inspector", ..] => true,
        ["compare" | "preview-selected" | "review" | "review-mapping" | "_permission", ..] => true,
        _ => false,
    }
}

fn reserve_launch() -> Result<()> {
    use olo_protocol::{Client, ClientError, Reply, Request};
    use std::time::{Duration, Instant};

    // A slow launch can span a desktop reload. Reuse the reservation
    // unless the previous compositor has left. Keep one connection per
    // process and release it before lingering for the clipboard.
    static RESERVATION: std::sync::Mutex<Option<Client>> = std::sync::Mutex::new(None);
    let mut previous = RESERVATION.lock().unwrap().take();
    let acquired = previous.is_some();
    let restoring = restarting() || acquired;
    let deadline = Instant::now() + Duration::from_secs(if restoring { 30 } else { 3 });
    loop {
        let client = if let Some(mut client) = previous.take() {
            client.set_deadline(deadline);
            Ok(client)
        } else {
            Client::connect_until(deadline)
        };
        let admission = client.and_then(|mut client| {
            let reply = client.request(&Request::BeginOtalkLaunch)?;
            Ok((client, reply))
        });
        match admission {
            Ok((client, Reply::Ok)) => {
                *RESERVATION.lock().unwrap() = Some(client);
                if !acquired {
                    olo_kit::on_looper_exit(|| drop(RESERVATION.lock().unwrap().take()));
                }
                return Ok(());
            }
            Err(ClientError::Closed | ClientError::Io(_)) if restoring && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err @ (ClientError::Closed | ClientError::Io(_))) => return Err(err).context("Could not check Preferences ▸ Experimental with the desktop."),
            _ => bail!("Enable OTalk in Preferences ▸ Experimental first."),
        }
    }
}

fn run(args: Vec<String>) -> Result<()> {
    let (path, args) = match args.as_slice() {
        [flag, path, args @ ..] if flag == "--profile" => (Some(Path::new(path)), args),
        rest => (None, rest),
    };
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let args = args.as_slice();
    // Check before creating a profile, forwarding a launch or letting the kit
    // consume an older window's saved state, even on a restart.
    if opens_window(args) {
        reserve_launch()?;
    }
    match args {
        [] | ["help" | "-h" | "--help"] => {
            println!("{} {HELP}\nStandalone demos", program_name());
            for names in otalk_examples::DEMOS.chunks(5) {
                println!("  {}", names.join("  "));
            }
            return Ok(());
        }
        ["version" | "--version"] => {
            return output(&json!({
                "build": env!("CARGO_PKG_VERSION"),
                "host": otalk_package::HOST,
                "language": otalk_lang::COMPILER_VERSION,
                "kit": otalk_lang::HOST_API,
                "package": otalk_package::FORMAT,
                "window": otalk_runtime::WINDOW_FORMAT,
                "database": otalk_store::db::SCHEMA_VERSION,
                "client": otalk_tools::VERSION,
                "data": otalk_data::VERSION,
                "worker": otalk_sandbox::VERSION,
                "sharing": otalk_share::FORMAT
            }));
        }
        // The comparison runs on its own display. Each child verifies the
        // screen and launch identity that the enabled parent recorded.
        ["_preview", folder, side] => return preview::window(Path::new(folder), side),
        ["provider-demo", id] => return desktop::planner(id),
        ["_permission"] => return permission::window(),
        ["samples", dir] => {
            let dir = Path::new(dir);
            std::fs::create_dir(dir)?;
            std::fs::create_dir(dir.join("apps"))?;
            std::fs::create_dir(dir.join("layers"))?;
            let mut manifest = vec![];
            for p in otalk_examples::samples()? {
                p.write_dir(dir.join("apps").join(&p.manifest.id))?;
                manifest.push(p.inspect()?);
            }
            for (id, source) in otalk_examples::layers().into_iter().chain(otalk_examples::demo_layers()) {
                profile::export(&dir.join("layers").join(format!("{id}.otalk")), source.as_bytes())?;
            }
            return output(&manifest);
        }
        ["guide"] | ["guide", _] => {
            let topic = args.get(1).copied().unwrap_or("start");
            let guide = otalk_tools::guide(topic);
            if topic != "api" && program_name() == "olo-otalk" {
                println!("{}", guide.replace("`otalk ", "`olo-otalk "));
            } else {
                println!("{guide}");
            }
            return Ok(());
        }
        ["create", name, publisher, dir] => {
            let package = otalk_tools::create(name, publisher)?;
            package.write_dir(dir)?;
            return output(&package.inspect()?);
        }
        ["inspect", path] => return output(&Package::open(path)?.preview()?),
        ["inspect-layer", path] => return output(&Layer::open(path)?.preview()?),
        ["pack", source, file] => return output(&Package::open(source)?.pack(file)?),
        ["pack-layer", source, file] => return output(&Layer::open(source)?.pack(file)?),
        _ => (),
    }
    if let ["bundled", rest @ ..] = args {
        // Another program can ask for a place in Rex before anyone has
        // opened the app.
        let (id, place) = match rest {
            [id] => (id, None),
            [id @ "rex", place] => (id, Some(*place)),
            _ => bail!("Choose one bundled app."),
        };
        ensure!(path.is_none(), "Use open to choose a specific profile.");
        return bundled::open(id, place);
    }
    // A desktop app can install a private Rex profile long after startup.
    // Use the same host registration for initial and later installs.
    otalk_package::observe_live_inputs(broker::live_inputs);
    otalk_package::coordinate_activation(activation::coordinate);
    match args {
        ["demo", id, "--no-open"] => {
            let path = path.context("Choose a new profile with --profile for this demo.")?;
            return output(&broker::initialize_demo(path, id)?);
        }
        ["demo", name] | ["demo", name, _] => {
            let path = path.context("Choose a new profile with --profile for this demo.")?;
            let standalone = args.len() == 2;
            let id = args.get(2).copied().unwrap_or(name);
            // The kit claims OLO_RESTORE when it starts. Leave it for the
            // windows and reuse only the fixture the old process opened.
            if restarting() {
                ensure!(
                    path.is_absolute() && standalone == otalk_examples::DEMOS.contains(name) && profile::read(&path.join(".fixture"), 16)? == name.as_bytes(),
                    "Reopen the original sample profile."
                );
            } else if standalone {
                broker::initialize_demo(path, name)?;
            } else {
                broker::initialize(path, name)?;
            }
            if id == "inspector" {
                return broker::inspector(&Profile::new(Some(path))?);
            }
            return desktop::open(Profile::new(Some(path))?, id, &[]);
        }
        ["demo", ..] => bail!("Choose one demo or a sample profile and an app. See {} help.", program_name()),
        ["init", name] => {
            let root = path.context("Supply --profile and a new absolute path for the sample apps.")?;
            return output(&broker::initialize(root, name)?);
        }
        _ => (),
    }
    let profile = Profile::new(path)?;
    let reg = profile.registry();
    match args {
        ["document", id] => output(&documents::call(&profile, id, None)?),
        ["document", id, "--window", n] => output(&documents::call(&profile, id, Some(n))?),
        ["rex", "inventory" | "commands" | "keymap" | "perform"] => output(&terminal::call(&profile, args[1])?),
        ["new-app"] | ["new-app", _] => new_window::open(profile, args.get(1).copied()),
        ["new-apps"] => output(&new_app::list(&profile)?),
        ["preview-app", id] => output(&new_app::preview(&profile, id)?),
        ["submit-app", id] => output(&new_app::submit(&profile, id)?),
        ["review-app", id] => output(&new_app::review(&profile, id)?),
        ["discard-app", id] => {
            new_app::discard(&profile, id)?;
            output(&json!({"discarded": id}))
        }
        ["open-package"] | ["open-package", _] => parcel::open(profile, args.get(1).map(std::path::PathBuf::from)),
        ["send-preview", path] => exchange::preview(path),
        ["try-package", path, digest] => exchange::trial(&profile, path, digest),
        ["adopt-feature", app, path, digest] => exchange::adopt(&profile, app, path, digest),
        ["apply-feature", app, draft, base] => exchange::apply_feature(&profile, app, draft, base),
        ["_owner"] => broker::serve(&profile),
        ["_requested", id] => desktop::open(profile, id, &["_requested"]),
        ["client"] => client(editing(&profile)?),
        ["client", app, request] => client(editing(&profile)?.for_question(app, request)),
        ["open", id, flags @ ..] => {
            let mut rest = flags.iter();
            while let Some(&flag) = rest.next() {
                match flag {
                    "--file" => {
                        rest.next().context("Supply the absolute path of a file to open.")?;
                    }
                    "--safe" | "--private" | "--new-window" | "--timings" => (),
                    "--quick-terminal" if *id == "rex" => (),
                    link if *id == "rex" && link.starts_with("rex://") => (),
                    path if olo_kit::instance::argument_path(path).is_some() => (),
                    _ => bail!("Unknown option {flag}."),
                }
            }
            desktop::open(profile, id, flags)
        }
        ["probe", id] | ["probe", id, "--safe"] => {
            let _gate = activation::launch_lock(&profile, id)?;
            let owner = broker::Broker::acquire(&profile)?;
            let _lease = desktop::lease(&profile, id, args.len() == 3)?;
            let attempt = (args.len() == 2).then(|| startup::Attempt::start(&profile, id, true)).transpose()?;
            let mut runtime = host::build(&profile, &owner, id, args.len() == 3, host::Mode::Probe, None, Default::default())?;
            runtime.open()?;
            let view = runtime.render(720., 560.)?;
            if let Some(attempt) = attempt {
                attempt.presented(&profile, id)?;
            }
            output(&json!({"app":id,"controls":view.walk().count(),"safe":args.len()==3}))
        }
        ["measure", id, path] => {
            let mut d = reg.edit(id)?;
            d.put(Layer::open(path)?)?;
            let (receipt, timings) = otalk_tools::activate_measured(&reg, &d, "local measurement")?;
            output(&json!({"receipt":receipt,"times":timings}))
        }
        ["compare-update", path] | ["compare-update", path, _] => {
            let choices = serde_json::from_str(args.get(2).copied().unwrap_or("{}"))?;
            output(&reg.compare(Package::open(path)?, &choices)?)
        }
        ["compare", id, draft] => output(&preview::start(&profile, id, draft)?),
        ["preview-selected", id, draft, path] => preview::selected(&profile, id, draft, Path::new(path)),
        ["migration", id, draft] => output(&broker::Broker::acquire(&profile)?.migration(id, draft)?),
        ["plan-layer", id, action] => output(&reg.edit(id)?.plan(&serde_json::from_str(action)?)?),
        ["effects", name] => output(&preview::effects(&profile, name)?),
        ["stop-preview", name] => output(&preview::stop(&profile, name)?),
        ["list"] => output(&reg.list()?),
        ["watch", id] => watch(&profile, id, Save::Check),
        ["watch", id, "--apply"] => watch(&profile, id, Save::Apply),
        ["watch", id, "--apply", "--timings"] => watch(&profile, id, Save::Measure),
        ["status", id] => output(&reg.status(id)?),
        ["history", id] => output(&reg.history(id)?),
        ["acknowledge-start", id, serial] => {
            startup::acknowledge(&profile, id, serial.parse()?)?;
            output(&json!({"app":id,"acknowledged":true}))
        }
        ["diagnose", id] => {
            let status = reg.status(id)?;
            let active = reg.edit(id).and_then(|draft| otalk_tools::compile(&reg, &draft));
            let base = reg.base(id).and_then(|draft| otalk_tools::compile(&reg, &draft));
            let attempts = startup::pending(&profile, id)?;
            let report = reg.diagnose(id)?;
            output(&json!({"version":1,"package":{"id":status.id,"revision":status.revision,"version":status.version,
                "layers":status.layers,"disabled":status.disabled,"enabled":status.enabled,"installed":status.installed},
                "report":report,"unfinished":attempts,"after_checking":attempts.as_ref().and_then(|a|a.acknowledgement(id)),"active_compiles":active.is_ok(),
                "base_compiles":base.is_ok(),"safe_start":["open",id,"--safe"]}))
        }
        ["register" | "unregister", id] => output(&launcher::register(&profile, id, args[0] == "register")?),
        ["enable", id] => output(&reg.enable(id, true)?),
        ["plan-removal", id] => output(&launcher::removal(&profile, id)?),
        ["disable" | "remove", id] => output(&launcher::deactivate(&profile, id, args[0] == "remove")?),
        ["export", id, file] => output(&reg.base(id)?.base.pack(file)?),
        ["export-layer", id, layer, target] => {
            let draft = reg.edit(id)?;
            let layer = draft.layers.iter().find(|l| l.info().id == *layer).context("No layer with that ID.")?;
            output(&layer.pack(target)?)
        }
        ["export-rule", id, rule, target] => {
            let draft = reg.edit(id)?;
            let program = otalk_tools::compile(&reg, &draft)?;
            output(&draft.rule(&program, rule)?.pack(target)?)
        }
        ["review", id, number, period, options @ ..] => {
            let request = permission::Review::new(&profile, id, number, period, options)?;
            output(&broker::Broker::acquire(&profile)?.review(request)?)
        }
        ["access", id] => {
            let draft = reg.edit(id)?;
            let p = otalk_tools::compile(&reg, &draft)?;
            let needs = p.needs.iter().enumerate().map(|(i, n)| json!({"number":i+1,"operation":n.access.to_string(),"fields":n.fields})).collect::<Vec<_>>();
            output(&json!({"id":id,"revision":draft.expected,"requests":needs,
                "layers":draft.effective()?.layer_access}))
        }
        ["review-mapping", id, draft] => output(&permission::mapping(&profile, id, draft)?),
        ["inspector"] => broker::inspector(&profile),
        ["card" | "pair" | "peers" | "forget" | "inbox" | "received" | "send" | "receive" | "offer", ..] => sharing::run(&profile, args),
        ["records"] | ["backup" | "restore" | "undo-record", _] => broker::records(&profile, args),
        ["check", id] => check(&profile, &reg.edit(id)?),
        ["check-source", path] => check(&profile, &reg.propose(Package::open(path)?)?),
        ["preview", id] | ["preview", id, _] => {
            let mut draft = reg.edit(id)?;
            if let Some(layer) = args.get(2) {
                draft.put(Layer::open(layer)?)?;
            }
            let v = otalk_tools::validate(&reg, &draft)?;
            let mut fixture = fixture(&profile, id)?;
            fixture.settings = draft.effective()?.settings;
            let preview = otalk_check::preview_with(v.program, &fixture, &[], &v.dependencies, Default::default())?;
            output(&json!({"preview":preview,"report":v.report}))
        }
        _ => {
            let draft = match args {
                ["install" | "update", source] | ["update", source, _] => {
                    let package = Package::open(source)?;
                    let installed = reg.list()?.iter().any(|r| r.id == package.manifest.id && r.installed);
                    ensure!(installed == (args[0] == "update"), "Use install for a new app and update for an installed app.");
                    let choices = serde_json::from_str(args.get(2).copied().unwrap_or("{}"))?;
                    match reg.update(package, &choices)? {
                        otalk_package::Proposal::Ready(draft) => *draft,
                        otalk_package::Proposal::Conflicts(conflicts) => {
                            output(&json!({"applied":false,"conflicts":conflicts}))?;
                            bail!("Review the conflicts before updating.");
                        }
                    }
                }
                ["repair", id] => reg.repair(id)?,
                ["repair", id, file] => {
                    let package = Package::open(file)?;
                    ensure!(package.manifest.id == *id, "Choose the original package for {id}.");
                    reg.restore_base(&package)?
                }
                ["rollback", id] => reg.rollback(id)?,
                ["rollback", id, rev] => reg.revision(id, rev)?,
                ["layer", id, op, rest @ ..] => {
                    let mut d = reg.edit(id)?;
                    match (*op, rest) {
                        ("adopt", [file, choices]) => {
                            let decisions = serde_json::from_str(choices)?;
                            let conflicts = d.adopt(Layer::open(file)?, &decisions)?;
                            if !conflicts.is_empty() {
                                output(&json!({"applied":false,"conflicts":conflicts}))?;
                                bail!("Choose which edits to merge, take or skip.");
                            }
                        }
                        ("add", [file]) => d.put(Layer::open(file)?)?,
                        ("rename", [layer, name]) => d.rename_layer(layer, name)?,
                        ("duplicate", [layer, copy, name]) => d.duplicate_layer(layer, copy, name)?,
                        ("enable" | "disable", [id]) => d.toggle(id, *op == "enable")?,
                        ("remove", [id]) => d.remove(id)?,
                        ("order", ids) => d.reorder(&ids.iter().map(|s| s.to_string()).collect::<Vec<_>>())?,
                        _ => bail!("Check the layer command and arguments with {} help.", program_name()),
                    }
                    d
                }
                ["setting", id, name, raw] => {
                    let mut d = reg.edit(id)?;
                    let value: Value = serde_json::from_str(raw).context("Use JSON for the setting value.")?;
                    if value.is_null() {
                        d.settings.remove(*name);
                    } else {
                        d.settings.insert(name.to_string(), value);
                    }
                    d
                }
                _ => bail!("Unknown command or missing argument. See {} help.", program_name()),
            };
            output(&otalk_tools::activate(&reg, &draft, "command")?)
        }
    }
}

fn fixture(profile: &Profile, id: &str) -> Result<otalk_check::Fixture> {
    let mut fixture = otalk_check::Fixture { ..Default::default() };
    if profile.fixture()? && matches!(id, "hours" | "billing") {
        fixture.clock = otalk_examples::CLOCK_MS;
        fixture.seed = otalk_examples::SEED;
        fixture.rows = match std::fs::read_to_string(profile.root.join(".fixture"))?.as_str() {
            "atlas" | "large" => otalk_examples::Profile::Atlas,
            "rae" => otalk_examples::Profile::Rae,
            _ => otalk_examples::Profile::Blank,
        }
        .rows()?;
    }
    Ok(fixture)
}

fn check(profile: &Profile, draft: &Draft) -> Result<()> {
    let validation = otalk_tools::validate(&profile.registry(), draft)?;
    output(&validation.report)?;
    ensure!(validation.report.passed(), "Review the failing checks above.");
    Ok(())
}

/// Read a large line without letting a missing newline exhaust the host.
fn next_request(reader: &mut impl BufRead) -> io::Result<Option<Result<String>>> {
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        let end = chunk.iter().position(|&b| b == b'\n');
        let len = end.unwrap_or(chunk.len());
        if len == 0 && chunk.is_empty() && buf.is_empty() {
            return Ok(None);
        }
        if buf.len() + len > LIMIT {
            reader.skip_until(b'\n')?;
            return Ok(Some(Err(anyhow::anyhow!("Request exceeds 4 MiB."))));
        }
        buf.extend(&chunk[..len]);
        let done = chunk.is_empty() || end.is_some();
        reader.consume(len + usize::from(end.is_some()));
        if done {
            return Ok(Some(String::from_utf8(buf).context("Send each request as UTF-8.")));
        }
    }
}

/// An agent gets the same answer from this client as the person would from
/// the window of the app.
fn editing(profile: &Profile) -> Result<otalk_tools::Client> {
    Ok(otalk_tools::Client::new(&profile.root).with_provider_schemas(otalk_providers::schemas())?.with_window(otalk_kit::Desktop::accepts))
}

fn client(api: otalk_tools::Client) -> Result<()> {
    // Keep mutations ordered. A cancellation can interrupt the running request.
    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(8);
        let worker = scope.spawn(|| -> Result<()> {
            for line in rx {
                writeln!(io::stdout().lock(), "{}", api.json(&line))?;
            }
            Ok(())
        });
        let mut input = io::stdin().lock();
        while let Some(line) = next_request(&mut input)? {
            match line {
                Err(e) => output(&json!({"version":1,"ok":false,"error":{"code":"invalid_input","message":e.to_string()}}))?,
                Ok(line) => {
                    let msg = serde_json::from_str::<Value>(&line).ok();
                    if matches!(msg.as_ref().and_then(|v| v["op"].as_str()), Some("cancel" | "progress")) {
                        writeln!(io::stdout().lock(), "{}", api.json(&line))?;
                    } else if tx.try_send(line).is_err() {
                        output(&json!({"version":1,"ok":false,"id":msg.and_then(|v|v.get("id").cloned()),
                            "error":{"code":"busy","message":"Wait for an earlier request to finish."}}))?;
                    }
                }
            }
        }
        drop(tx);
        worker.join().map_err(|_| anyhow::anyhow!("The editing worker stopped."))?
    })
}

#[derive(Clone, Copy)]
enum Save {
    Check,
    Apply,
    Measure,
}

fn watched(reg: &otalk_package::Registry, draft: &Draft, save: Save) -> Result<Value> {
    match save {
        Save::Check => {
            reg.save(draft, "editor")?;
            let checked = otalk_tools::validate(reg, draft)?;
            Ok(json!({"draft":draft.id,"report":checked.report}))
        }
        Save::Apply => Ok(serde_json::to_value(otalk_tools::activate_watched(reg, draft)?)?),
        Save::Measure => {
            let (receipt, times) = otalk_tools::activate_watched_measured(reg, draft)?;
            Ok(json!({"receipt":receipt,"times":times}))
        }
    }
}

fn watch(profile: &Profile, id: &str, save: Save) -> Result<()> {
    let reg = profile.registry();
    let check = || -> Result<Value> {
        let draft = reg.read_layers(id)?;
        let live = reg.edit(id)?;
        ensure!(live.expected == draft.expected, "Source changed during the save. Review the newer revision.");
        if live.layers == draft.layers {
            return Ok(json!({"active":live.expected,"changed":false}));
        }
        watched(&reg, &draft, save)
    };
    reg.follow_layers(id, || match check() {
        Ok(reply) => output(&reply),
        Err(e) => output(&json!({"ok":false,"error":format!("{e:#}")})),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watched_edit_keeps_newer_source_and_records_a_broken_draft() -> Result<()> {
        use otalk_package::{Phase, Registry};
        let root = tempfile::tempdir()?;
        let reg = Registry::new(root.path());
        let install = reg.propose(Package::create("notes", "Notes", "local")?)?;
        let original = otalk_tools::activate(&reg, &install, "install")?;
        let path = reg.layer_path("notes", "caption")?;
        let first = r#"// @layer {"id":"caption","app":"notes","name":"Caption","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("First")
"#;
        std::fs::write(&path, first)?;
        let old = reg.read_layers("notes")?;
        let newer = first.replace("First", "Second");
        std::fs::write(&path, &newer)?;
        assert!(watched(&reg, &old, Save::Measure).unwrap_err().to_string().contains("Another save"));
        assert_eq!(reg.history("notes")?.last().unwrap().phase, Phase::Cancelled);
        assert_eq!(std::fs::read_to_string(&path)?, newer);
        assert_eq!(reg.status("notes")?, original);

        std::fs::write(&path, first.replace("Text(", "Unknown("))?;
        let broken = reg.read_layers("notes")?;
        assert!(watched(&reg, &broken, Save::Apply).is_err());
        assert_eq!(reg.history("notes")?.last().unwrap().phase, Phase::Rejected);
        assert_eq!(reg.load("notes", &broken.id)?, broken);
        assert_eq!(reg.status("notes")?, original);

        std::fs::write(&path, newer)?;
        let fixed = reg.read_layers("notes")?;
        let applied = watched(&reg, &fixed, Save::Apply)?;
        assert_eq!(applied["revision"], reg.status("notes")?.revision);
        assert!(reg.launch("notes", false)?.source.contains("Second"));
        std::fs::write(&path, first)?;
        let timed = watched(&reg, &reg.read_layers("notes")?, Save::Measure)?;
        assert_eq!(timed["receipt"]["previous"], applied["revision"]);
        assert_eq!(timed["receipt"]["revision"], reg.status("notes")?.revision);
        let times = &timed["times"];
        for key in ["compile_us", "check_us", "activation_us", "save_overlap_us"] {
            assert!(times[key].is_u64());
        }
        assert!(times["save_overlap_us"].as_u64() <= times["check_us"].as_u64());
        assert!(reg.launch("notes", false)?.source.contains("First"));
        Ok(())
    }

    #[test]
    fn an_agent_hears_what_the_window_of_the_app_would_refuse() -> Result<()> {
        use otalk_kit::Desktop;
        use std::{os::unix::fs::PermissionsExt as _, sync::Arc};
        let root = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(root.path()))?;
        let registry = profile.registry();
        let base = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("tables")?)?, "install")?.revision;
        assert!(otalk_tools::requests::ask(&registry, "tables", "tips", &base, None, "Show a tip under the sheet.")?.is_none());
        let api = editing(&profile)?.for_question("tables", "tips");
        let send = |id: &str, mut message: Value| -> Result<Value> {
            for (name, value) in [("version", json!(1)), ("id", json!(id)), ("app", json!("tables")), ("base", json!(base))] {
                message[name] = value;
            }
            Ok(serde_json::from_str(&api.json(&message.to_string()))?)
        };
        let footer = "sheetFooter(suggestions, summaryVisible, calculateTotals)";
        let tip = |id: &str, size: &str| {
            send(id, json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":footer,"new":format!("Text(\"Type = for a formula.\", id: \"tip\"{size})\n                {footer}")}]}))
        };
        let refused = tip("small", ", size: 10")?;
        assert_eq!(refused["result"]["valid"], false, "{refused:#}");
        assert!(refused["result"]["issues"].to_string().contains("size setting on Text"), "{refused:#}");
        let early = send("early", json!({"op":"reply","request":"tips","draft":refused["result"]["draft"]}))?;
        assert_eq!(early["error"]["code"], "rejected", "{early:#}");
        let fixed = tip("plain", "")?;
        assert_eq!(fixed["result"]["valid"], true, "{fixed:#}");

        // Nobody could change an app that this check refuses as it is.
        for id in otalk_examples::DEMOS {
            let package = otalk_examples::demo(id)?;
            if !package.manifest.dependencies.is_empty() {
                continue;
            }
            let program = Arc::new(package.effective(&[])?.compile(&[])?);
            let screen = || otalk_check::preview_with(program.clone(), &Default::default(), &[], &[], Default::default());
            Desktop::accepts(&program, &screen).with_context(|| format!("The window of {id} refuses its own screen"))?;
        }
        Ok(())
    }

    #[test]
    fn resumes_after_an_invalid_line() -> Result<()> {
        let input = format!("{}\n{{}}\nlast", "x".repeat(4 * 1024 * 1024 + 1));
        let mut lines = io::BufReader::with_capacity(317, input.as_bytes());
        assert!(next_request(&mut lines)?.unwrap().is_err());
        assert_eq!(next_request(&mut lines)?.unwrap()?, "{}");
        assert_eq!(next_request(&mut lines)?.unwrap()?, "last");
        assert!(next_request(&mut lines)?.is_none());
        Ok(())
    }
}
