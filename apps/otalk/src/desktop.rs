use std::sync::Arc;

use anyhow::Result;
use otalk_kit::{Desktop, Foundation};

use crate::{
    broker::{self, Broker},
    host, offers,
    profile::Profile,
};

fn register(profile: &Profile, id: &str, private: bool) -> Result<std::sync::mpsc::Receiver<otalk_kit::Barrier>> {
    crate::activation::register(profile, id, private)?.ok_or_else(|| anyhow::anyhow!("{id} is already opening or running on another display. Retry on its original display."))
}

fn acknowledge(flags: &[&str]) -> Result<()> {
    // The original caller closed its startup pipe before a re-exec.
    if flags.contains(&"_requested") && !crate::restarting() {
        crate::wire::write_packet(&mut std::io::stdout(), &true)?;
    }
    Ok(())
}

/// Only these installed native views accept files directly from Tracker.
/// Registration offers Open With and leaves the user's defaults alone.
pub(super) fn document(id: &str) -> Option<(Foundation, &'static str)> {
    Some(match id {
        "draw" => (Foundation::VectorCanvas, "application/x-olo-draw;"),
        "recorder" => (Foundation::WaveEditor, "audio/vnd.wave;audio/x-wav;"),
        "tables" => (Foundation::SheetEditor, "text/csv;"),
        "compare" => (Foundation::ComparisonView, "inode/directory;text/plain;image/png;image/jpeg;image/gif;image/bmp;image/webp;image/tiff;"),
        "databases" => (Foundation::DatabaseBrowser, "application/vnd.sqlite3;"),
        "fontbook" => (Foundation::FontBrowser, "font/ttf;font/otf;font/collection;"),
        "paint" => (Foundation::PaintCanvas, "application/x-olo-paint;image/png;"),
        _ => return None,
    })
}

fn foundation(id: &str, base: &otalk_package::Package) -> Result<Foundation> {
    let kind = match id {
        "tracker" => Foundation::Files,
        "activity" => Foundation::Activity,
        "rdp" => Foundation::RemoteDisplay,
        "rex" => Foundation::Rex,
        "diskusage" => Foundation::Storage,
        "screenshot" => Foundation::Capture,
        "calculator" => Foundation::Calculator,
        _ => match document(id) {
            Some((host, _)) => host,
            None => return Ok(Foundation::None),
        },
    };
    Ok(if otalk_examples::matches_demo_base(id, base)? { kind } else { Foundation::None })
}

pub fn open(profile: Profile, id: &str, flags: &[&str]) -> Result<()> {
    let link = flags.iter().copied().find(|s| s.starts_with("rex://"));
    if let Some(url) = link {
        anyhow::ensure!(id == "rex" && flags.len() == 1 && otalk_kit::accepts_terminal_link(url).map_err(anyhow::Error::msg)?, "Choose a Rex link or open the file path in Tracker.");
    }
    let quick = id == "rex" && flags.contains(&"--quick-terminal");
    let terminal = id == "rex" && !flags.contains(&"--private") && !flags.contains(&"--safe");
    anyhow::ensure!(!quick || terminal && flags == ["--quick-terminal"], "Open Quick Terminal on its own in the installed Rex profile.");
    let mut files = Vec::new();
    // A restarted editor restores each window from its own handoff.
    // Its original launch path may now name a different file or be gone.
    let restoring_document = document(id).is_some() && crate::restarting();
    let mut args = flags.iter();
    while let Some(&flag) = args.next() {
        let file = match flag {
            "--file" => *args.next().ok_or_else(|| anyhow::anyhow!("Supply a file after --file."))?,
            file if file.starts_with('/') => file,
            _ => continue,
        };
        if restoring_document {
            continue;
        }
        let path = std::path::Path::new(file);
        anyhow::ensure!(files.len() < 32, "Open at most 32 items together.");
        if terminal {
            anyhow::ensure!(path.is_absolute() && path.is_dir(), "Choose an existing local folder by its absolute path.");
            files.push(path.canonicalize()?);
        } else if id == "compare" {
            anyhow::ensure!(path.is_absolute() && (path.is_file() || path.is_dir()), "Choose an existing file or folder by its absolute path.");
            files.push(path.to_owned());
        } else {
            anyhow::ensure!(path.is_absolute() && path.is_file(), "Choose an existing file by its absolute path.");
            files.push(path.to_owned());
        }
    }
    let safe = flags.contains(&"--safe");
    let private = flags.contains(&"--private");
    let launching = crate::activation::launch_lock(&profile, id)?;
    // The previous app_server may have exited while a source change
    // held this lock. Check before forwarding files or recording a start.
    crate::reserve_launch()?;
    let instance = crate::launcher::instance(&profile, id, safe, private);
    let lease = lease(&profile, id, safe)?;
    // Validate file launches before forwarding them to an existing window.
    let checked = if !files.is_empty() && document(id).is_some() {
        anyhow::ensure!(!safe && !private, "Open files in a regular window of the installed app.");
        let draft = broker::load(&profile, id, false)?;
        anyhow::ensure!(otalk_examples::matches_demo_base(id, &draft.base)?, "Only the installed app can open these files.");
        Some(draft)
    } else {
        None
    };
    let mut args = files.iter().map(|p| p.to_str().map(str::to_owned).ok_or_else(|| anyhow::anyhow!("Choose a path that can be passed as text."))).collect::<Result<Vec<_>>>()?;
    if quick {
        args.push("--quick-terminal".into());
    }
    if let Some(link) = link {
        args.push(link.to_owned());
    }
    if olo_kit::instance::forward(&instance, &args) {
        return acknowledge(flags);
    }
    let draft = match checked {
        Some(draft) => draft,
        None => broker::load(&profile, id, safe)?,
    };
    let native = if private || safe { Foundation::None } else { foundation(id, &draft.base)? };
    anyhow::ensure!(!terminal || args.is_empty() || native == Foundation::Rex, "This workspace needs the installed Rex package.");
    if native == Foundation::Files {
        otalk_kit::prepare_folder_previews();
    }
    let registry = profile.registry();
    olo_kit::on_looper_exit(olo_kit::instance::close);
    let participant = (!safe).then(|| register(&profile, id, private)).transpose()?;
    let attempt = (participant.is_some() && !private).then(|| crate::startup::Attempt::start(&profile, id, false)).transpose()?;
    let pending = attempt.clone();
    if let Some(on_quit) = attempt.clone() {
        let app = id.to_owned();
        let root = profile.clone();
        olo_kit::on_looper_exit(move || {
            if let Err(error) = on_quit.cancel_idle(&root, &app) {
                eprintln!("Could not check the startup marker for {app}. {error}");
            }
        });
    }
    let program = otalk_tools::compile(&registry, &draft)?;
    let size = otalk_kit::opening_size(&program);
    let owner = Arc::new(Broker::acquire(&profile)?);
    let updates = offers::Updates::default();
    let build = {
        let windows = (!private && !safe).then(|| Arc::new(host::Windows::new(updates.clone(), draft.expected.as_deref(), program)));
        let id = id.to_owned();
        let owner = Arc::clone(&owner);
        let profile = profile.clone();
        move |start| host::build(&profile, &owner, &id, safe, if private { host::Mode::Private } else { host::Mode::Window }, windows.as_deref(), start)
    };
    let mut desktop = Desktop::with_start(&instance, &draft.base.manifest.name, build.clone()).size(size.0, size.1).subscribe(&owner.socket, id).open_files(files).private(private);
    if safe && !draft.base.manifest.assets.is_empty() {
        desktop = desktop.assets(draft.effective()?.assets);
    }
    if native != Foundation::None {
        desktop = desktop.foundation(native, draft.base.clone());
    }
    if profile.fixture()? {
        desktop = desktop.clock(otalk_examples::CLOCK_MS);
    }
    let dir = profile.root.join(id);
    if native == Foundation::Rex {
        desktop = desktop.terminal_profile(&dir.join("terminal"), quick && !crate::restarting(), flags.contains(&"--new-window"), link.filter(|_| !crate::restarting()))?;
        crate::rex::program_panels::install()?;
        crate::terminal::listen(&profile)?;
    }
    if !private && flags.contains(&"--timings") {
        desktop = desktop.timings(dir.join("timings"));
    }
    if !private {
        desktop = desktop.drafts(dir.join(if safe { "safe-windows" } else { "window-drafts" }));
    }
    if safe || private {
        let owner = owner.clone();
        let id = id.to_owned();
        desktop = desktop.access_check(move || owner.missing_read(&id));
    }
    if !safe {
        if let Some(rx) = participant {
            desktop = desktop.barriers(rx);
        }
        desktop = desktop.sandboxed_revisions(&registry, id, build)?;
        if !private {
            let app = id.to_owned();
            let started = profile.clone();
            let attempt = std::sync::Mutex::new(attempt);
            desktop = desktop.authoring(&profile.root, id).rendered(move |revision, success| {
                if success
                    && let Some(attempt) = attempt.lock().unwrap().take_if(|a| {
                        a.revision == revision
                            || registry.status(&app).is_ok_and(|s| s.revision == revision && s.decision.phase == otalk_package::Phase::Reverted && s.decision.revision.as_ref() == Some(&a.revision))
                    })
                    && let Err(error) = attempt.presented(&started, &app)
                {
                    eprintln!("Could not clear the startup marker for {app}. {error}");
                }
                if let Err(e) = registry.rendered(&app, revision, success) {
                    eprintln!("Could not record the first frame of {app} at {revision}. {e}");
                }
            });
            desktop = desktop.trusted_host(crate::editor::Editor { owner: owner.clone(), profile: profile.clone(), app: id.to_owned() });
            let first_profile = profile.clone();
            let first_owner = owner.clone();
            let first_app = id.to_owned();
            desktop = desktop.import_window(move |window, vm| host::import_first(&first_profile, &first_owner, &first_app, window, vm));
            let access_owner = owner.clone();
            let review_owner = owner.clone();
            let access_app = id.to_owned();
            let review_app = id.to_owned();
            let review_profile = profile.clone();
            desktop = desktop.access(
                move || access_owner.missing_read(&access_app),
                move |request| {
                    review_owner.review(crate::permission::Review::for_window(&review_profile, &review_app, &request.operation)?)?;
                    Ok(())
                },
            );
            desktop = desktop.inspection(dir.join("windows"));
            if let Some(rx) = offers::listen(&profile, id, updates)? {
                desktop = desktop.offers(rx);
            }
        }
    }
    // Compilation and starting the data service can also span a reload.
    if let Err(error) = crate::reserve_launch() {
        if let Some(attempt) = &pending {
            attempt.cancel_idle(&profile, id)?;
        }
        return Err(error);
    }
    drop(launching);
    acknowledge(flags)?;
    olo_kit::on_looper_exit(move || drop(lease));
    drop(owner);
    desktop.run_local();
    Ok(())
}

/// These two programs can open only the synthetic projection in the binary.
pub fn planner(id: &str) -> Result<()> {
    use otalk_providers::{DEMO_CLOCK_MS, FREE_SOURCE, NativeHost, PLANNER_SOURCE};
    let (source, name) = match id {
        "planner" => (PLANNER_SOURCE, "Planner"),
        "availability" => (FREE_SOURCE, "Availability"),
        _ => anyhow::bail!("Choose planner or availability."),
    };
    let key = format!("olo.otalk.examples.{id}");
    let id = id.to_owned();
    let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app: source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let size = otalk_kit::opening_size(&program);
    Desktop::new(&key, name, move || {
        let projection = otalk_providers::demo(&id, &program)?;
        let host = NativeHost::new(&program, projection)?;
        Ok(otalk_sandbox::Runtime::launch(program.clone(), vec![], Box::new(host), DEMO_CLOCK_MS, 1, "UTC")?)
    })
    .clock(DEMO_CLOCK_MS)
    .size(size.0, size.1)
    .run();
    Ok(())
}

pub fn lease(profile: &Profile, id: &str, safe: bool) -> Result<std::fs::File> {
    profile.registry().active_path(id)?;
    let guard = profile.lock(&format!("app-{id}"))?;
    if safe {
        guard.try_lock().map_err(|_| anyhow::anyhow!("Close {id} before opening it in safe mode."))?;
    } else {
        guard.try_lock_shared().map_err(|_| anyhow::anyhow!("Close the safe window before opening {id}."))?;
    }
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_alone_cannot_mount_a_desktop_component() -> Result<()> {
        for id in ["calculator", "activity", "diskusage", "screenshot", "tracker", "rex", "rdp", "draw", "recorder", "tables", "compare", "databases", "fontbook", "paint"] {
            let mut base = otalk_examples::demo(id)?;
            assert!(foundation(id, &base)? != Foundation::None);
            base.files.get_mut("app.otalk").unwrap().push(b' ');
            assert!(foundation(id, &base)? == Foundation::None);
        }
        Ok(())
    }

    #[test]
    fn installed_native_demos_keep_their_own_components_after_an_upgrade() -> Result<()> {
        let history = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/otalk-examples/history");
        for (id, expected) in [
            ("activity", Foundation::Activity),
            ("calculator", Foundation::Calculator),
            ("diskusage", Foundation::Storage),
            ("rex", Foundation::Rex),
            ("screenshot", Foundation::Capture),
            ("tracker", Foundation::Files),
        ] {
            let prior = otalk_package::Package::open(history.join(format!("{id}-v1")))?;
            for mut base in [prior, otalk_examples::demo(id)?] {
                assert!(foundation(id, &base)? == expected);
                base.files.get_mut("catalogs/en.json").unwrap().push(b' ');
                assert!(foundation(id, &base)? == Foundation::None);
            }
        }
        assert!(foundation("fieldbook", &otalk_examples::demo("fieldbook")?)? == Foundation::None);
        Ok(())
    }

    #[test]
    fn a_failed_handoff_cannot_start_an_unregistered_window() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("two")))?;
        for private in [false, true] {
            let held = profile.lock(&format!("host-{}-hours", u8::from(private)))?;
            held.lock()?;
            assert!(register(&profile, "hours", private).is_err());
        }
        Ok(())
    }
}
