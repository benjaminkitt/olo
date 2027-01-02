//! One click in Deskbar opens the installed app. Only a first launch can
//! create an installation. Switching the preference never writes a profile.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use otalk_package::Registry;

use crate::{activation, broker, desktop, profile, profile::Profile};

/// Rex can open at a `place`: a link or a folder that `open rex` takes.
pub(super) fn open(id: &str, place: Option<&str>) -> Result<()> {
    let shared = matches!(id, "hours" | "billing" | "notebook");
    ensure!(shared || otalk_examples::DEMOS.contains(&id), "Unknown bundled app.");
    // After a reload the saved windows come back. The place they were
    // opened at may be gone.
    let place = place.filter(|_| !crate::restarting());
    if let Some(place) = place {
        // `desktop` checks it again. A wrong one must not install the app.
        let link = otalk_kit::accepts_terminal_link(place).map_err(anyhow::Error::msg)?;
        let folder = || olo_kit::instance::argument_path(place).is_some_and(|path| path.is_dir());
        ensure!(link || folder(), "Choose a Rex link or an existing folder by its absolute path.");
    }
    // The first click installs the app, but not while the other Olo Rex
    // Client runs. (`desktop` asks again, for every way to open it.)
    let desktops_own = || data().and_then(|data| earlier_demo(&data, &Registry::new(data.join("otalk")), id)).is_ok_and(|demo| demo.is_none());
    if id == "rex"
        && !crate::restarting()
        && desktops_own()
        && let Err(other) = otalk_kit::one_client::look(place)
    {
        return Ok(other.finish()?);
    }
    let result = prepare(id, shared).and_then(|profile| {
        // A deliberate click should open a workspace even when Rex normally
        // starts in the background for Quick Terminal. A place opens one too.
        let flag = (id == "rex" && !crate::restarting()).then(|| place.unwrap_or("--new-window"));
        // The same menu item may resolve to another installation later.
        // A reload must keep every saved window with its original records.
        olo_kit::restart_with_args(vec!["--profile".into(), profile.root.as_os_str().into(), "open".into(), id.into()]);
        desktop::open_bundled(profile, id, flag.as_slice())
    });
    if let Err(error) = &result
        && !crate::restarting()
        && crate::reserve_launch().is_ok()
    {
        // Deskbar launches detached. A diagnostic on stderr alone would
        // leave the person wondering why the menu did nothing.
        let message = olo_kit::tr!("Couldn’t open this item: {}", error.to_string());
        olo_kit::run("olo.otalk.launch", |_| {
            olo_kit::widgets::alert::open_app_alert("OTalk Apps", "stop", &message, &["OK"], |_| {});
        });
    }
    result
}

fn data() -> Result<PathBuf> {
    Ok(olo_xdg::user_data_home().context("Choose an absolute data directory.")?.join("olo"))
}

fn prepare(id: &str, shared: bool) -> Result<Profile> {
    let data = data()?;
    let desktop = Profile::new(Some(&data.join("otalk")))?;
    let gate = desktop.lock("bundled-install")?;
    gate.lock()?;
    crate::reserve_launch()?;
    let restoring = crate::restarting();
    // Build the shared sample off to the side, before connecting the live
    // broker. Its fictional data and grants must stay in its own profile.
    let profile = if shared { shared_profile(&data, restoring)? } else { standalone_profile(&data, &desktop, id)? };
    otalk_package::observe_live_inputs(broker::live_inputs);
    otalk_package::coordinate_activation(activation::coordinate);
    if ensure_installed(&profile, id, profile.root == desktop.root && !restoring)? {
        // Different cold launches publish to the same record store. Finish
        // the first binding before another package can start its activation.
        broker::Broker::acquire(&profile)?.connect(&broker::load(&profile, id, false)?, false)?;
    }
    Ok(profile)
}

fn shared_profile(data: &Path, restoring: bool) -> Result<Profile> {
    let path = data.join("otalk-demo");
    if !restoring && !path.try_exists()? {
        broker::initialize(&path, "atlas")?;
    }
    ensure!(path.is_dir(), "The sample profile is missing.");
    let profile = Profile::new(Some(&path))?;
    ensure!(profile.fixture()?, "The folder {} already contains another profile.", path.display());
    Ok(profile)
}

fn standalone_profile(data: &Path, desktop: &Profile, id: &str) -> Result<Profile> {
    let Some(demo) = earlier_demo(data, &desktop.registry(), id)? else { return Ok(desktop.clone()) };
    let profile = Profile::new(Some(&demo))?;
    ensure!(profile::read(&profile.root.join(".fixture"), 16)? == id.as_bytes(), "The folder {} holds another app.", demo.display());
    Ok(profile)
}

/// The profile that the earlier command-line instructions made for this
/// app. An existing desktop installation always wins, including a removal.
fn earlier_demo(data: &Path, desktop: &Registry, id: &str) -> Result<Option<PathBuf>> {
    let mut demo = data.join(format!("otalk-demo-{id}"));
    if id == "sam" && !demo.try_exists()? {
        demo = data.join("otalk-sam-11");
    }
    Ok((!desktop.active_path(id)?.try_exists()? && demo.try_exists()?).then_some(demo))
}

fn ensure_installed(profile: &Profile, id: &str, first_launch: bool) -> Result<bool> {
    let registry = profile.registry();
    if registry.active_path(id)?.try_exists()? {
        let status = registry.status(id)?;
        ensure!(status.installed, "This app was removed. Reinstall it before opening it.");
        ensure!(status.enabled, "This app is disabled. Enable it before opening it.");
        return Ok(false);
    }
    ensure!(first_launch && !profile.fixture()?, "The installed copy of {id} is missing.");
    let draft = registry.propose(otalk_examples::demo(id)?)?;
    ensure!(draft.expected.is_none(), "The installation changed. Open the app again.");
    otalk_tools::activate(&registry, &draft, "bundled")?;
    Ok(true)
}

/// Check after activation recovery and before forwarding a launch. A
/// package can declare any publisher. Compare the original package so
/// personal changes to the installed copy still open normally.
pub(super) fn check_origin(profile: &Profile, id: &str) -> Result<()> {
    let base = profile.registry().base(id)?.base;
    ensure!(otalk_examples::matches_bundled_base(id, &base)?, "A different app is installed under the name {id}.");
    Ok(())
}

#[cfg(test)]
mod tests;
