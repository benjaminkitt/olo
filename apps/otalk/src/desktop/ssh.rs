//! A personal Rex tool uses the installation whose directory contains it.
//! Neither the tool request nor the window title identifies that app.

use std::{
    fs::File,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::Mutex,
};

use anyhow::{Context, Result, ensure};
use olo_kit::app_access::{InstalledApp, RememberedAccess};
use otalk_kit::LoginRevision;
use otalk_package::{Draft, Package, Registry};

use crate::profile::Profile;

struct Installed {
    registry: Registry,
    receipt: PathBuf,
    directory: File,
    id: String,
    name: String,
    publisher: String,
    terminal: bool,
    checked: Mutex<(u64, u32, String)>,
}

impl Installed {
    fn new(profile: &Profile, draft: &Draft, published: &Package, terminal: bool) -> Result<Self> {
        let m = &published.manifest;
        let registry = profile.registry();
        let receipt = registry.active_path(&m.id)?;
        let dir = profile.root.join(&m.id);
        let directory = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&dir)?;
        let active = registry.status(&m.id)?;
        ensure!(
            active.installed
                && active.enabled
                && draft.expected.as_ref() == Some(&active.revision)
                && draft.base.manifest.id == m.id
                && draft.base.manifest.publisher == m.publisher
                && active.publisher == m.publisher
                && active.version == m.version
                && active.name == m.name,
            "The app installation changed."
        );
        Ok(Self {
            registry,
            receipt,
            directory,
            id: m.id.clone(),
            name: m.name.clone(),
            publisher: m.publisher.clone(),
            terminal,
            checked: Mutex::new((active.generation, active.version, active.revision)),
        })
    }

    fn current(&self) -> Result<u64> {
        let path = self.receipt.parent().context("Missing app directory.")?;
        let original = self.directory.metadata()?;
        let now = path.symlink_metadata()?;
        ensure!(path.canonicalize()? == path && now.is_dir() && now.mode() & 0o077 == 0 && (now.dev(), now.ino()) == (original.dev(), original.ino()), "The app directory changed.");
        let mut checked = self.checked.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.registry.status(&self.id)?;
        ensure!(active.installed && active.enabled && active.name == self.name && active.publisher == self.publisher, "The installation changed.");
        if checked.0 == active.generation && checked.1 == active.version && checked.2 == active.revision {
            return Ok(active.generation);
        }
        // Ordinary edits can keep the installation. Read the published
        // package again only when a different revision becomes active.
        ensure!(active.generation > checked.0 && active.revision != checked.2, "The installation was reset.");
        let draft = self.registry.base(&self.id)?;
        let published = self.registry.installed_base(&draft)?;
        let m = &published.manifest;
        ensure!(
            draft.expected.as_ref() == Some(&active.revision)
                && m.name == self.name
                && m.publisher == self.publisher
                && m.version == active.version
                && (!self.terminal || otalk_examples::matches_demo_base("rex", &published)?),
            "The published app changed."
        );
        *checked = (active.generation, active.version, active.revision);
        Ok(active.generation)
    }
}

struct Binding {
    access: RememberedAccess,
    id: String,
    name: String,
    watch: olo_watch::Watch,
}

fn bind(profile: &Profile, draft: &Draft, published: &Package, local: RememberedAccess) -> Result<Binding> {
    ensure!(local.enabled() && published.manifest.id == "rex", "Missing Rex installation.");
    let terminal = Installed::new(profile, draft, published, true)?;
    let root = profile.root.clone();
    let mut paths = vec![terminal.receipt.clone()];
    // A damaged personal profile must never inherit ordinary Rex access.
    let personal = root.file_name().is_some_and(|n| n == "rex-tools");
    let (parent, access) = if personal {
        ensure!(root.canonicalize()? == root && crate::profile::read(&root.join(".fixture"), 3)? == b"rex", "Invalid tool profile.");
        let dir = root.parent().context("Missing parent app.")?;
        let app = dir.file_name().and_then(|n| n.to_str()).context("Missing parent app ID.")?;
        let owner = Profile::new(Some(dir.parent().context("Missing parent profile.")?))?;
        ensure!(owner.root.join(app) == dir, "Invalid parent profile.");
        let registry = owner.registry();
        let draft = registry.edit(app)?;
        let package = registry.installed_base(&draft)?;
        let parent = Installed::new(&owner, &draft, &package, false)?;
        let access = RememberedAccess::open(dir, &owner.key, &parent.id, &parent.publisher);
        paths.extend([parent.receipt.clone(), root.join(".fixture")]);
        (Some(parent), access)
    } else {
        (None, local)
    };
    let caller = parent.as_ref().unwrap_or(&terminal);
    let (id, name) = (caller.id.clone(), caller.name.clone());
    let access = access
        .while_current(move || terminal.current().is_ok() && parent.as_ref().is_none_or(|app| crate::profile::read(&root.join(".fixture"), 3).is_ok_and(|b| b == b"rex") && app.current().is_ok()));
    let observed = access.clone();
    let watch = olo_watch::watch(paths, move |_| {
        let observed = observed.clone();
        olo_kit::app_kit::pool::run(move || observed.refresh()).detach();
    })
    .context("Cannot follow the app installation.")?;
    ensure!(access.refresh(), "The app is no longer available.");
    Ok(Binding { access, id, name, watch })
}

/// Saved logins belong to this installation only. A personal Rex tool
/// can use its parent's SSH agent without gaining any of its logins.
fn bind_login(profile: &Profile, draft: &Draft, local: RememberedAccess) -> Result<(InstalledApp, Option<LoginRevision>, olo_watch::Watch)> {
    ensure!(profile.root.file_name().is_none_or(|n| n != "rex-tools") && local.enabled(), "This profile has no saved login access.");
    let published = profile.registry().installed_base(draft)?;
    let m = &published.manifest;
    let terminal = m.id == "rex";
    ensure!(!terminal || otalk_examples::matches_demo_base("rex", &published)?, "Missing Rex installation.");
    let installed = Installed::new(profile, draft, &published, terminal)?;
    let receipt = installed.receipt.clone();
    let generation = installed.checked.lock().unwrap_or_else(|e| e.into_inner()).0;
    let revision = terminal.then(|| LoginRevision::new(generation));
    let active = revision.clone();
    let access = local.while_current(move || {
        let Ok(checked) = installed.current() else { return false };
        if let Some(revision) = &active {
            revision.advance(checked);
        }
        true
    });
    let observed = access.clone();
    let watch = olo_watch::watch([receipt], move |_| {
        let observed = observed.clone();
        olo_kit::app_kit::pool::run(move || observed.refresh()).detach();
    })
    .context("Cannot follow the app installation.")?;
    ensure!(access.refresh(), "The app installation changed.");
    let app = InstalledApp::new(access, &m.id, &m.name, generation).context("Missing app identity.")?;
    Ok((app, revision, watch))
}

pub(super) fn login(profile: &Profile, draft: &Draft, local: RememberedAccess) -> Option<(InstalledApp, Option<LoginRevision>)> {
    if std::env::var_os("OLO_SCREEN").is_some_and(|v| !v.is_empty()) || olo_kit::agent::invoking() {
        return None;
    }
    let (app, revision, watch) = bind_login(profile, draft, local).ok()?;
    olo_kit::on_looper_exit(move || drop(watch));
    Some((app, revision))
}

pub(super) fn installation(profile: &Profile, draft: &Draft, published: &Package, local: RememberedAccess) -> Option<(RememberedAccess, String, String)> {
    if std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty()) || olo_kit::agent::invoking() {
        return None;
    }
    let Binding { access, id, name, watch } = bind(profile, draft, published, local).ok()?;
    olo_kit::on_looper_exit(move || drop(watch));
    Some((access, id, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc, time::Duration};

    fn install_parent(profile: &Profile) -> Result<RememberedAccess> {
        let registry = profile.registry();
        let draft = registry.propose(Package::create("counter", "Counter", "local")?)?;
        otalk_tools::activate(&registry, &draft, "install")?;
        Ok(RememberedAccess::open(&profile.root.join("counter"), &profile.key, "counter", "local"))
    }

    fn launch(profile: &Profile) -> Result<Binding> {
        let draft = crate::broker::load(profile, "rex", false)?;
        let (_, published) = super::super::installed_host(profile, &draft)?.context("Missing native Rex host.")?;
        let local = RememberedAccess::open(&profile.root.join("rex"), &profile.key, "rex", &published.manifest.publisher);
        bind(profile, &draft, &published, local)
    }

    #[test]
    fn saved_logins_stay_with_the_installed_app_when_it_starts_a_rex_tool() -> Result<()> {
        let tmp = tempfile::tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(&tmp.path().join("apps")))?;
        let access = install_parent(&profile)?;
        let draft = profile.registry().edit("counter")?;
        let (app, revision, _watch) = bind_login(&profile, &draft, access.clone())?;
        assert!(revision.is_none());
        assert_eq!((app.app_id(), app.app()), ("counter", "Counter"));
        assert_eq!(Some(app.installation()), access.installation());
        let path = profile.root.join("counter/rex-tools");
        crate::broker::initialize_demo(&path, "rex")?;
        let tool = Profile::new(Some(&path))?;
        assert!(bind_login(&tool, &tool.registry().edit("rex")?, access.clone()).is_err());
        profile.registry().enable("counter", false)?;
        assert!(!app.refresh());
        profile.registry().enable("counter", true)?;
        assert!(!app.refresh());
        assert!(access.enabled());
        Ok(())
    }

    #[test]
    fn an_edited_rex_can_request_a_new_login_but_a_replacement_cannot_inherit_it() -> Result<()> {
        let tmp = tempfile::tempdir_in("/var/tmp")?;
        let root = tmp.path().join("apps");
        crate::broker::initialize_demo(&root, "rex")?;
        let profile = Profile::new(Some(&root))?;
        let registry = profile.registry();
        let mut edit = registry.edit("rex")?;
        let access = RememberedAccess::open(&root.join("rex"), &profile.key, "rex", "olo");
        let (app, revision, _watch) = bind_login(&profile, &edit, access)?;
        let revision = revision.context("Missing Rex revision.")?;
        let before = revision.generation();
        edit.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Personal edit\n");
        let next = otalk_tools::activate(&registry, &edit, "edit")?;
        assert!(app.refresh());
        assert!(next.generation > before);
        assert_eq!(revision.generation(), next.generation);
        let original = tmp.path().join("original");
        fs::rename(&root, &original)?;
        crate::broker::initialize_demo(&root, "rex")?;
        assert!(!app.refresh());
        fs::rename(&root, tmp.path().join("replacement"))?;
        fs::rename(original, &root)?;
        assert!(!app.refresh());
        Ok(())
    }

    #[test]
    fn the_tool_follows_its_app_across_edits_and_retires_when_the_app_is_disabled() -> Result<()> {
        let tmp = tempfile::tempdir_in("/var/tmp")?;
        let owner = Profile::new(Some(&tmp.path().join("apps")))?;
        let access = install_parent(&owner)?;
        access.remember("rex:open:ssh-forwarding", "SSH Agent Forwarding…").map_err(anyhow::Error::msg)?;
        let path = owner.root.join("counter/rex-tools");
        crate::broker::initialize_demo(&path, "rex")?;
        let profile = Profile::new(Some(&path))?;
        let tool = launch(&profile)?;
        assert_eq!((tool.id.as_str(), tool.name.as_str()), ("counter", "Counter"));
        assert_eq!(tool.access.installation(), access.installation());
        let local = RememberedAccess::open(&path.join("rex"), &profile.key, "rex", "olo");
        assert!(local.enabled() && local.installation() != tool.access.installation());
        let registry = owner.registry();
        let mut edit = registry.edit("counter")?;
        edit.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Personal edit\n");
        otalk_tools::activate(&registry, &edit, "edit")?;
        assert!(tool.access.refresh());
        let (changed, retired) = mpsc::channel();
        tool.access.add_observer(move || {
            let _ = changed.send(());
        });
        registry.enable("counter", false)?;
        retired.recv_timeout(Duration::from_secs(5)).context("The running tool missed the disabled app.")?;
        assert!(!tool.access.enabled());
        assert!(launch(&profile).is_err());
        registry.enable("counter", true)?;
        assert!(!tool.access.refresh());
        assert!(access.allows("rex:open:ssh-forwarding"));
        assert!(local.enabled());
        Ok(())
    }

    #[test]
    fn a_replaced_or_spoofed_parent_cannot_inherit_the_running_tools_identity() -> Result<()> {
        let tmp = tempfile::tempdir_in("/var/tmp")?;
        let owner = Profile::new(Some(&tmp.path().join("apps")))?;
        let original = install_parent(&owner)?.installation().context("Missing installation identity.")?;
        let dir = owner.root.join("counter");
        let path = dir.join("rex-tools");
        crate::broker::initialize_demo(&path, "rex")?;
        let profile = Profile::new(Some(&path))?;
        let tool = launch(&profile)?;
        let previous = tmp.path().join("previous");
        fs::rename(&dir, &previous)?;
        let replacement = install_parent(&owner)?;
        fs::rename(previous.join("rex-tools"), &path)?;
        assert!(!tool.access.refresh());
        assert_ne!(Some(original), replacement.installation());
        assert_eq!(launch(&profile)?.access.installation(), replacement.installation());
        let registry = owner.registry();
        let mut receipt = registry.status("counter")?;
        receipt.publisher = "someone else".into();
        fs::write(registry.active_path("counter")?, serde_json::to_vec(&receipt)?)?;
        assert!(launch(&profile).is_err());
        fs::remove_file(registry.active_path("counter")?)?;
        assert!(launch(&profile).is_err());
        Ok(())
    }
}
