//! What other desktops' programs expect of a graphical session. systemd's
//! `graphical-session.target` is how services tied to one (the desktop
//! portals, which GTK 4, libadwaita, Chrome and Flatpak apps read the
//! colour scheme, file choosers and more through) know there is one: they
//! refuse to start without it. It can't be started by hand, only pulled in
//! by a session's own target, as compositors' `<name>-session.target`s do.
//! Which portal backends serve an Olo session is set in
//! `olo-portals.conf` (xdg-desktop-portal picks the file by the first
//! name in `XDG_CURRENT_DESKTOP` that has one, so `Olo:GNOME` still
//! finds Olo's); Olo's own backend (olo-portal: screen sharing) is
//! described to it by `olo.portal` in `~/.local/share/xdg-desktop-portal/
//! portals`. xdg-desktop-portal reads both when it starts, so it is
//! restarted (if running) when they change.
//!
//! Only a real session does this: it changes the user's systemd manager.

use std::path::{Path, PathBuf};

use crate::log;

const TARGET: &str = "olo-session.target";
/// What the target was called before the rename (Tabula); a session that
/// started on that build upgrades in place with it running.
const OLD_TARGET: &str = "tabula-session.target";

const TARGET_UNIT: &str = "\
# Written by olo-session: the Olo desktop is running.
[Unit]
Description=Olo Desktop session
Documentation=https://github.com/benmyles/olo
BindsTo=graphical-session.target
Before=graphical-session.target
Wants=graphical-session-pre.target
After=graphical-session-pre.target
";

/// Every portal interface named, so none falls to another desktop's
/// backends: Olo's portal for what it serves (screen sharing and remote
/// control, screenshots, keeping awake, Open and Save panels, Open With,
/// the permission dialogs other portals ask through, the desktop's look
/// as Settings, notifications), the keyring (olo-secrets:
/// `OLO_SECRETS_PORTAL`) for programs' secrets, and none for the rest (no backend: the portal says the
/// interface isn't there).
const PORTALS: &str = "\
# Written by olo-session: the desktop portals for Olo.
[preferred]
default=none
org.freedesktop.impl.portal.Secret=olo-secrets
org.freedesktop.impl.portal.Settings=olo
org.freedesktop.impl.portal.Notification=olo
org.freedesktop.impl.portal.ScreenCast=olo
org.freedesktop.impl.portal.RemoteDesktop=olo
org.freedesktop.impl.portal.Inhibit=olo
org.freedesktop.impl.portal.Screenshot=olo
org.freedesktop.impl.portal.Access=olo
org.freedesktop.impl.portal.Account=olo
org.freedesktop.impl.portal.FileChooser=olo
org.freedesktop.impl.portal.AppChooser=olo
org.freedesktop.impl.portal.Background=olo
org.freedesktop.impl.portal.Email=olo
org.freedesktop.impl.portal.Wallpaper=olo
org.freedesktop.impl.portal.GlobalShortcuts=olo
org.freedesktop.impl.portal.Print=olo
org.freedesktop.impl.portal.Lockdown=none
org.freedesktop.impl.portal.Clipboard=none
org.freedesktop.impl.portal.InputCapture=none
org.freedesktop.impl.portal.Usb=none
org.freedesktop.impl.portal.DynamicLauncher=none
";

/// xdg-desktop-portal reads the configuration of every desktop
/// `XDG_CURRENT_DESKTOP` names, and Olo's says `Olo:GNOME` (for Qt,
/// `olo_xdg::CURRENT_DESKTOP`): it gathered Settings from GNOME's and
/// GTK's backends as well as Olo's, starting GNOME's portal (and
/// gnome-control-center under it). So while an Olo session runs, the
/// portal service alone is told the desktop is Olo: a drop-in in the
/// user's runtime unit folder (`$XDG_RUNTIME_DIR/systemd/user`), gone
/// with the session (`stop`) or the login.
const PORTAL_DROP_IN: &str = "\
# Written by olo-session while an Olo session runs: the portals read
# Olo's configuration alone (olo-portals.conf), not GNOME's too.
[Service]
Environment=XDG_CURRENT_DESKTOP=Olo
";

/// Every user service started while an Olo session runs uses GIO's own
/// files, as what olo-session starts does (`olo_xdg::GIO_LOCAL`): at
/// login systemd starts uresourced (a GLib program) with the session's
/// target, and GLib started gvfs for it (a fresh Fedora 45, 2026-11-07).
/// A drop-in for all services (`service.d`) in the runtime unit folder,
/// gone with the session (`stop`) or the login.
fn gio_drop_in() -> String {
    let mut s = String::from("# Written by olo-session while an Olo session runs: GIO uses its own\n# files, not GNOME's gvfs.\n[Service]\n");
    for (k, v) in olo_xdg::GIO_LOCAL {
        s.push_str(&format!("Environment={k}={v}\n"));
    }
    s
}

fn gio_drop_in_path(runtime: &Path) -> PathBuf {
    runtime.join("systemd/user/service.d/olo-gio.conf")
}

/// Where [`PORTAL_DROP_IN`] goes, in the runtime directory `runtime`.
fn portal_drop_in(runtime: &Path) -> PathBuf {
    runtime.join("systemd/user/xdg-desktop-portal.service.d/olo.conf")
}

/// Olo's backend (olo-portal, which olo-session runs), for
/// xdg-desktop-portal to find.
const OLO_PORTAL: &str = "\
# Written by olo-session: Olo's portal backend (olo-portal).
[portal]
DBusName=org.freedesktop.impl.portal.desktop.olo
Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.RemoteDesktop;org.freedesktop.impl.portal.Inhibit;org.freedesktop.impl.portal.Screenshot;org.freedesktop.impl.portal.Access;org.freedesktop.impl.portal.Account;org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.AppChooser;org.freedesktop.impl.portal.Background;org.freedesktop.impl.portal.Email;org.freedesktop.impl.portal.Wallpaper;org.freedesktop.impl.portal.GlobalShortcuts;org.freedesktop.impl.portal.Print;org.freedesktop.impl.portal.Settings;org.freedesktop.impl.portal.Notification;
";

/// The keyring's portal backend: whoever answers for the keyring
/// (`org.freedesktop.secrets`): olo-secrets.
const OLO_SECRETS_PORTAL: &str = "\
# Written by olo-session: the keyring's portal backend (olo-secrets).
[portal]
DBusName=org.freedesktop.secrets
Interfaces=org.freedesktop.impl.portal.Secret;
";

/// Where the session's setup goes: the config and data folders, absolute
/// ones only, as XDG has them (none: no home folder to set up in).
fn homes() -> Option<(PathBuf, PathBuf)> {
    Some((olo_xdg::user_config_home()?, olo_xdg::user_data_home()?))
}

/// Write `text` to `path` unless it is there already; whether it changed.
/// Only a regular file is read, without waiting (a FIFO there is replaced
/// unread), and the text goes in through a file of its own
/// (`olo_xdg::replace_file`).
fn put(path: &Path, text: &str) -> std::io::Result<bool> {
    if already(path, text) {
        return Ok(false);
    }
    olo_xdg::replace_file(path, text.as_bytes())?;
    Ok(true)
}

/// Whether `path` holds `text` already: read only as a regular file (one
/// a link names too), without waiting.
fn already(path: &Path, text: &str) -> bool {
    olo_xdg::reference::read_text(path, text.len() as u64).is_some_and(|t| t == text)
}

/// What changed in setting up the files under `config` (`~/.config`)
/// and `data` (`~/.local/share`).
struct Written {
    /// The session's target unit is new.
    unit: bool,
    /// The portals' configuration (or our backend's description) is.
    portals: bool,
}

fn write_files(config: &Path, data: &Path, runtime: &Path) -> std::io::Result<Written> {
    // The ones from before the rename (a new session is never Tabula).
    let _ = std::fs::remove_file(config.join("xdg-desktop-portal").join("tabula-portals.conf"));
    let _ = std::fs::remove_file(config.join("systemd").join("user").join(OLD_TARGET));
    let conf = put(&config.join("xdg-desktop-portal").join("olo-portals.conf"), PORTALS)?;
    let backend = put(&data.join("xdg-desktop-portal").join("portals").join("olo.portal"), OLO_PORTAL)?;
    let backend = put(&data.join("xdg-desktop-portal").join("portals").join("olo-secrets.portal"), OLO_SECRETS_PORTAL)? || backend;
    let drop_in = put(&portal_drop_in(runtime), PORTAL_DROP_IN)? | put(&gio_drop_in_path(runtime), &gio_drop_in())?;
    let unit = put(&config.join("systemd").join("user").join(TARGET), TARGET_UNIT)? || drop_in;
    if let Some(bin_dir) = crate::exe().parent() {
        // (An error setting up other programs' file associations is
        // logged, and sign-in goes on.)
        if let Err(e) = open_for_others(bin_dir, config, &data.join("applications"), &olo_xdg::open::choices_file_in(config)) {
            log(format!("could not let other programs open files in Olo's apps: {e}"));
        }
        command_names(bin_dir);
    }
    Ok(Written { unit, portals: conf || backend || drop_in })
}

/// `pbcopy` and `pbpaste` on PATH, as macOS has them: links to Olo's
/// (`olo-pbcopy`, `olo-pbpaste`) beside them in `bin_dir` (first on the
/// session's PATH), never over a program of that name already there.
fn command_names(bin_dir: &Path) {
    for (name, ours) in [("pbcopy", "olo-pbcopy"), ("pbpaste", "olo-pbpaste")] {
        let link = bin_dir.join(name);
        if bin_dir.join(ours).is_file() && std::fs::symlink_metadata(&link).is_err() {
            let _ = std::os::unix::fs::symlink(ours, &link);
        }
    }
}

/// Let other programs open files in Olo's apps, as Olo does: the hidden
/// desktop entries and `olo-mimeapps.list` `olo_xdg::open::for_others`
/// gives, in `apps` (the data folder's `applications`, whose
/// `mimeinfo.cache` is made again from what is there, as
/// update-desktop-database would, and written when it differs) and
/// `config`, the person's `choices` over Olo's; entries written before
/// and no longer wanted go. Olo's Chrome, once installed, is offered as
/// the default browser (`olo_xdg::open::browser_offer`).
fn open_for_others(bin_dir: &Path, config: &Path, apps: &Path, choices: &Path) -> std::io::Result<()> {
    open_for_others_with(bin_dir, config, apps, choices, || ())
}

/// [`open_for_others`], with `meanwhile` run right before the copy for
/// others is published, once its text is written (a test's way in).
fn open_for_others_with(bin_dir: &Path, config: &Path, apps: &Path, choices: &Path, meanwhile: impl FnOnce()) -> std::io::Result<()> {
    // The copy for others is left alone when it is, or could become, one
    // of the person's lists (one file with it, a link to it before it's
    // there, a link that can't be followed), or is or leads to a list
    // other programs read (`mimeapps.list`, `defaults.list`, another
    // desktop's, wherever it is), or two of the person's lists are one
    // file: else that list would become Olo's copy. Once
    // that's checked, the lists are held while the choices are read and
    // their copy written, so a save in Default Apps meanwhile waits and
    // keeps its choice; it's checked again once they're held, and right
    // before the copy is published, with the choices still in the folder
    // held and the copy where it was then, in the same folder (not
    // another profile's). A copy kept as a link is written through it,
    // as Default Apps writes it. A list of choices that can't be read
    // leaves the copy as it is too.
    let mirror = config.join("olo-mimeapps.list");
    let kinds = olo_xdg::mime::own_kinds_file_in(config);
    let lists = [choices, &mirror, &kinds];
    let apart = || {
        followed(&[choices, &kinds])?;
        olo_xdg::open::files_apart(&lists, &[&mirror]).and_then(|()| olo_xdg::open::apart_from_others(&lists, config, Some(apps), &[&mirror])).map_err(|e| e.to_string())
    };
    let held = apart()
        .and_then(|()| olo_xdg::open::lock_lists(choices).map_err(|e| format!("its folder can't be held: {e}")))
        .and_then(|held| apart().map(|()| held))
        .and_then(|held| std::fs::create_dir_all(config).and_then(|()| held.bind(&mirror)).map(|bound| (held, bound)).map_err(|e| format!("it can't be looked at: {e}")));
    // What's in `apps`, read whole before anything there is written: a
    // folder that can't be read whole keeps every entry in it.
    let listed = match std::fs::read_dir(apps).and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>()) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            log(format!("left the entries in {} as they are: {e}", apps.display()));
            Vec::new()
        }
    };
    let (entries, defaults) = olo_xdg::open::for_others(bin_dir, choices);
    for (name, text) in &entries {
        put(&apps.join(name), text)?;
    }
    for path in listed {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("olo.")
            && name.ends_with(".desktop")
            && !entries.iter().any(|(n, _)| *n == name)
            && olo_xdg::reference::read_text(&path, olo_xdg::desktop_entry::LARGEST).is_some_and(|t| t.lines().any(|l| l == olo_xdg::open::WRITTEN))
        {
            std::fs::remove_file(&path)?;
        }
    }
    // (Made every time, so a cache an earlier sign-in left stale, or
    // none, is made right though the entries are as they were. One that
    // can't be made whole or written is left as it is, and the copy and
    // the browser offer are still set up.)
    let cache = apps.join("mimeinfo.cache");
    if let Err(e) = olo_xdg::open::mime_cache(apps).and_then(|text| put(&cache, &text)) {
        log(format!("left {} as it is: {e}", cache.display()));
    }
    let defaults = defaults.map_err(|e| format!("{}, the person's choices, can't be read: {e}", choices.display()));
    match held.and_then(|held| defaults.map(|defaults| (held, defaults))) {
        Ok(((held, bound), defaults)) => {
            let still = || {
                meanwhile();
                apart().map_err(std::io::Error::other)
            };
            if !already(&mirror, &defaults)
                && let Err(e) = held.write(&bound, defaults.as_bytes(), still)
            {
                log(format!("left {} as it is: {e}", mirror.display()));
            }
        }
        Err(why) => log(format!("left {} as it is: {why}", mirror.display())),
    }
    olo_xdg::open::offer_browser_in(config, apps, &lists)?;
    Ok(())
}

/// Whether each of the person's `lists` (their choices, their own kinds)
/// can be read where it is. One that is a link that can't be followed,
/// or is missing under a folder that is one (`olo/` kept as a link to a
/// profile that is away), or can't be looked at, reads as no list. A
/// copy for others made now would leave the person's choices out, and
/// the link may name the copy once what it names is back. A list missing
/// from a real folder, or from no folder yet, is simply none. Err: why
/// not.
fn followed(lists: &[&Path]) -> Result<(), String> {
    for list in lists {
        if let Some((at, how, e)) = unreachable(list) {
            let what = if at == *list { "one of the person's lists" } else { "the folder of one of the person's lists" };
            return Err(format!("{}, {what}, {how}: {e}", at.display()));
        }
    }
    Ok(())
}

/// Why the file at `path` can't be reached, if it can't: it, else the
/// first folder above it that is there, is a link that can't be followed
/// or can't be looked at (which, how, and the error). A file missing from
/// a real folder, or from no folder yet, is simply not there: None.
pub(crate) fn unreachable(path: &Path) -> Option<(&Path, &'static str, std::io::Error)> {
    // The file, else each folder above it up to the first that's there.
    for at in path.ancestors() {
        match std::fs::symlink_metadata(at) {
            Ok(m) if m.file_type().is_symlink() => return std::fs::metadata(at).err().map(|e| (at, "is a link that can't be followed", e)),
            Ok(_) => return None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Some((at, "can't be looked at", e)),
        }
    }
    None
}

/// Begin the graphical session (blocks on systemd: call it off the main
/// thread), after the environment is exported, so the portals it lets
/// start find our display.
pub fn start() {
    let Some((config, data)) = homes() else { return };
    let written = match write_files(&config, &data, &crate::runtime_dir()) {
        Ok(w) => w,
        Err(e) => return log(format!("could not set up the graphical session: {e}")),
    };
    if written.unit
        && let Err(e) = olo_system::env::reload_units()
    {
        log(format!("could not reload systemd units: {e}"));
    }
    if let Err(e) = olo_system::env::start_unit(TARGET, true) {
        log(format!("could not start {TARGET}: {e}"));
    }
    // A portal started before (by an app) still has the old backends.
    if written.portals
        && let Err(e) = olo_system::env::try_restart_unit("xdg-desktop-portal.service")
    {
        log(format!("could not restart xdg-desktop-portal: {e}"));
    }
    if let Some(bin) = crate::exe().parent() {
        take_dconf(bin, &crate::runtime_dir());
        name_file_manager(bin, &crate::runtime_dir());
        name_keyring_in(bin, &crate::runtime_dir());
    }
    stop_gvfs();
}

/// gvfs's daemons, started before the session (at login systemd starts
/// uresourced, a GLib program, and GLib starts gvfs for it: a fresh
/// Fedora 45, 2026-11-07), stopped: nothing Olo runs uses them (what it
/// starts uses GIO's own files, `olo_xdg::GIO_LOCAL`).
fn stop_gvfs() {
    for unit in ["gvfs-daemon.service", "gvfs-metadata.service"] {
        if olo_system::env::user_unit_active(unit) {
            log(format!("{unit} was started before the session: stopped (Olo uses GIO's own files)"));
            if let Err(e) = olo_system::env::start_unit(unit, false) {
                log(format!("could not stop {unit}: {e}"));
            }
        }
    }
}

/// Olo's dconf service (olo-dconf) for `ca.desrt.dconf`, in GNOME's
/// dconf-service's place: D-Bus starts it on demand, as it would GNOME's.
fn dconf_service(bin: &Path) -> String {
    format!("[D-BUS Service]\nName=ca.desrt.dconf\nExec={}\n", bin.join("olo-dconf").display())
}

/// Where it's described while an Olo session runs: the runtime folder's
/// services, which the session bus reads before `~/.local/share`'s and
/// the system's (tried with dbus-broker 37: the same name in both, the
/// runtime folder's started), and which go with the login, so a GNOME
/// session later has GNOME's again.
fn dconf_service_path(runtime: &Path) -> PathBuf {
    runtime.join("dbus-1/services/ca.desrt.dconf.service")
}

/// The name programs ask to show a file in its folder (Chrome's Show in
/// folder, an app's Open Containing Folder).
const FILE_MANAGER: &str = "org.freedesktop.FileManager1";

/// Tracker for it, while an Olo session runs: the desktop's Tracker takes
/// the name, but while none has it (as Tracker restarts, or after an
/// upgrade) D-Bus started the system's file manager for it, GNOME's Files
/// on Fedora, which then kept it. Tracker started so (`--file-manager`)
/// answers without a window of its own.
fn file_manager_service(bin: &Path) -> String {
    format!("[D-BUS Service]\nName={FILE_MANAGER}\nExec={} --file-manager\n", bin.join("olo-tracker").display())
}

/// In the runtime folder's services, as dconf's (and gone with the
/// login: another desktop's session has its own file manager again).
fn file_manager_service_path(runtime: &Path) -> PathBuf {
    runtime.join(format!("dbus-1/services/{FILE_MANAGER}.service"))
}

/// Name Tracker for [`FILE_MANAGER`]. After the session's environment is
/// exported, so a Tracker D-Bus starts finds the session's display.
fn name_file_manager(bin: &Path, runtime: &Path) {
    if !bin.join("olo-tracker").is_file() {
        return;
    }
    match put(&file_manager_service_path(runtime), &file_manager_service(bin)) {
        Ok(true) => reload_bus(),
        Ok(false) => {}
        Err(e) => log(format!("could not name Tracker the file manager: {e}")),
    }
}

/// The keyring's name: what D-Bus starts for it while nobody answers.
const KEYRING: &str = "org.freedesktop.secrets";

/// `olo-secrets --activated` for it while an Olo session runs (its
/// activated.rs): it waits for the session's olo-secrets to take the
/// name, and never starts GNOME Keyring. D-Bus started GNOME Keyring
/// (the system's description) for a program asking at login before
/// olo-secrets had the name (Token Manager's service and DiskBackup's look
/// up their keys as they start), which asked for its password, and
/// olo-secrets, finding it running, asked again for each of its keyrings
/// (Ben, 2026-11-14: "i'm being asked for my keyring password to unlock
/// it twice").
fn keyring_service(bin: &Path) -> String {
    format!("[D-BUS Service]\nName={KEYRING}\nExec={} --activated\n", bin.join("olo-secrets").display())
}

/// In the runtime folder's services, as dconf's (gone with the login:
/// another desktop's session has GNOME Keyring's again).
fn keyring_service_path(runtime: &Path) -> PathBuf {
    runtime.join(format!("dbus-1/services/{KEYRING}.service"))
}

/// Name olo-secrets for [`KEYRING`] (the bus told to read its services
/// again if that changed): as the session starts, before the services
/// that ask for secrets, and again after an upgrade.
pub fn name_keyring() {
    if let Some(bin) = crate::exe().parent() {
        name_keyring_in(bin, &crate::runtime_dir());
    }
}

fn name_keyring_in(bin: &Path, runtime: &Path) {
    if !bin.join("olo-secrets").is_file() {
        return;
    }
    match put(&keyring_service_path(runtime), &keyring_service(bin)) {
        Ok(true) => reload_bus(),
        Ok(false) => {}
        Err(e) => log(format!("could not name olo-secrets for the keyring: {e}")),
    }
}

fn reload_bus() {
    if let Err(e) = olo_system::env::reload_bus_services() {
        log(format!("could not reload the session bus's services: {e}"));
    }
}

/// Name Olo's dconf service for `ca.desrt.dconf` (the bus told to read
/// its services again), before anything of the session can write a
/// setting: called as the session starts, before app_server.
pub fn name_dconf() {
    if let Some(bin) = crate::exe().parent() {
        name_dconf_in(bin, &crate::runtime_dir());
    }
}

fn name_dconf_in(bin: &Path, runtime: &Path) -> bool {
    if !bin.join("olo-dconf").is_file() {
        return false;
    }
    match put(&dconf_service_path(runtime), &dconf_service(bin)) {
        Ok(true) => reload_bus(),
        Ok(false) => {}
        Err(e) => {
            log(format!("could not name Olo's dconf service: {e}"));
            return false;
        }
    }
    true
}

/// Settings kept in dconf go through Olo's service from now on (named,
/// if it isn't yet), and GNOME's, if it was started (an app wrote a
/// setting before Olo's was named, or a session from before), is
/// stopped, so the next change starts Olo's. By its unit's state, not
/// the bus name: just started, GNOME's hadn't taken the name yet and
/// was left running.
fn take_dconf(bin: &Path, runtime: &Path) {
    if !name_dconf_in(bin, runtime) {
        return;
    }
    if olo_system::env::user_unit_active("dconf.service") {
        log("GNOME's dconf-service was started: stopped, Olo's answers from the next change");
        if let Err(e) = olo_system::env::start_unit("dconf.service", false) {
            log(format!("could not stop dconf.service: {e}"));
        }
    }
}

/// End it (the portals and other session services stop with it), and
/// take away the colours GTK 4 imports while Olo runs (app_server's
/// toolkits.rs).
pub fn stop() {
    let _ = std::fs::remove_file(crate::runtime_dir().join("olo").join("gtk-4.0.css"));
    let _ = std::fs::remove_file(portal_drop_in(&crate::runtime_dir()));
    let _ = std::fs::remove_file(gio_drop_in_path(&crate::runtime_dir()));
    let dconf = std::fs::remove_file(dconf_service_path(&crate::runtime_dir())).is_ok();
    let keyring = std::fs::remove_file(keyring_service_path(&crate::runtime_dir())).is_ok();
    if std::fs::remove_file(file_manager_service_path(&crate::runtime_dir())).is_ok() || dconf || keyring {
        reload_bus();
    }
    let _ = std::fs::remove_file(crate::runtime_dir().join(olo_xdg::legacy::OLD).join("gtk-4.0.css"));
    if let Err(e) = olo_system::env::start_unit(TARGET, false) {
        log(format!("could not stop {TARGET}: {e}"));
    }
    // Started by this session before it was upgraded from Tabula.
    let _ = olo_system::env::start_unit(OLD_TARGET, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The copy for others is left alone, and the rest of the setup goes
    /// on, when it is one of the person's lists (their choices, their own
    /// kinds) or could be: one file with it, a link to it before it's
    /// there, or a link that can't be followed (the copy there or not);
    /// and when two of those lists are one file.
    #[test]
    fn the_copy_for_others_is_left_alone_when_it_could_be_a_persons_list() {
        let mut wrong = Vec::new();
        for case in ["same file", "dangling", "loop", "not a folder", "kinds", "kinds dangling", "choices are the kinds", "choices dangling, copy there", "choices' folder dangling, copy there"] {
            let scratch = crate::test_dir::new("session-alias-");
            let dir = scratch.path();
            let (config, data, runtime) = (dir.join("config"), dir.join("data"), dir.join("run"));
            let (choices, mirror) = (config.join("olo/default-apps.list"), config.join("olo-mimeapps.list"));
            let list = "[Default Applications]\nx-test/chosen=chosen.desktop;\n";
            if case == "not a folder" {
                std::fs::create_dir_all(&config).unwrap();
                std::fs::write(config.join("olo"), list).unwrap();
            } else if case == "choices' folder dangling, copy there" {
                std::fs::create_dir_all(&config).unwrap();
                std::os::unix::fs::symlink("missing-profile", config.join("olo")).unwrap();
            } else {
                std::fs::create_dir_all(config.join("olo")).unwrap();
                let (link, to) = match case {
                    "loop" => (choices.clone(), "default-apps.list"),
                    "kinds" | "kinds dangling" => (config.join("olo/kinds.list"), "../olo-mimeapps.list"),
                    "choices are the kinds" => {
                        std::fs::write(&choices, list).unwrap();
                        (config.join("olo/kinds.list"), "default-apps.list")
                    }
                    "choices dangling, copy there" => (choices.clone(), "../missing/default-apps.list"),
                    _ => (choices.clone(), "../olo-mimeapps.list"),
                };
                std::os::unix::fs::symlink(to, link).unwrap();
            }
            let kept = matches!(case, "same file" | "kinds" | "choices dangling, copy there" | "choices' folder dangling, copy there");
            if kept {
                std::fs::write(&mirror, list).unwrap();
            }
            if let Err(e) = write_files(&config, &data, &runtime) {
                wrong.push(format!("{case}: the setup stopped: {e}"));
            } else if !config.join("systemd/user").join(TARGET).exists() {
                wrong.push(format!("{case}: no unit"));
            }
            let copy = std::fs::read_to_string(&mirror).ok();
            if copy != kept.then(|| list.to_owned()) {
                wrong.push(format!("{case}: the copy for others: {:?}", copy.map(|c| c.len())));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// The browser offer never takes the place of the copy for others,
    /// even when the config folder is the applications folder.
    #[test]
    fn the_browser_offer_never_replaces_the_copy_for_others() {
        let scratch = crate::test_dir::new("session-offer-");
        let (bin, shared) = (scratch.path().join("bin"), scratch.path().join("shared"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join(olo_xdg::open::CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\nExec=google-chrome %U\n").unwrap();
        open_for_others(&bin, &shared, &shared, &olo_xdg::open::choices_file_in(&shared)).unwrap();
        let copy = std::fs::read_to_string(shared.join("olo-mimeapps.list")).unwrap();
        assert!(copy.starts_with("# Written by olo-session"), "{copy}");
    }

    /// The session tells what it starts the one runtime folder it uses
    /// itself, absolute and never the folder it started in, when
    /// `XDG_RUNTIME_DIR` or `TMPDIR` is empty or relative. (The child only
    /// reads: no runtime file is made.)
    #[test]
    fn children_are_told_the_runtime_folder() {
        const CHILD: &str = "OLO_TEST_SESSION_RUNTIME";
        const SCRATCH: &str = "session-runtime-";
        // XDG_RUNTIME_DIR, TMPDIR (None: the case's own `tmp`) and a
        // resume record.
        let cases = [("", None, None), ("run", Some("tmp"), None), ("run", Some(""), None), ("run", None, Some("{"))];
        if let Some(case) = std::env::var_os(CHILD) {
            let here = std::env::current_dir().unwrap();
            let own_temp = here.join("tmp");
            // Only in a folder of this test's own, with its case's
            // variables, as its parent started it.
            let scratch = here.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(SCRATCH));
            let given = case.to_str().and_then(|c| c.parse::<usize>().ok()).and_then(|i| cases.get(i)).is_some_and(|&(runtime, temp, resume)| {
                let var = |key: &str| std::env::var_os(key);
                var("HOME") == Some(here.join("home").into())
                    && var("XDG_RUNTIME_DIR") == Some(runtime.into())
                    && var("TMPDIR") == Some(temp.map_or_else(|| own_temp.clone().into_os_string(), Into::into))
                    && var(crate::RESUME_ENV) == resume.map(Into::into)
            });
            assert!(scratch && given, "{case:?}: not this test's child");
            // The folder chosen before the session says anything: the
            // case's own temporary folder is the one under its working
            // folder it may be (no /run/user/UID).
            let expected = olo_xdg::runtime_dir();
            let resume = crate::take_resume();
            crate::take_runtime_dir(resume.is_some());
            let told = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default();
            let place = told.is_absolute() && (!told.starts_with(&here) || told == own_temp);
            assert!(place && told == expected && told == crate::runtime_dir(), "told {told:?}, expected {expected:?}, uses {:?}", crate::runtime_dir());
            return;
        }
        let mut wrong = Vec::new();
        for (i, (runtime, temp, resume)) in cases.into_iter().enumerate() {
            let scratch = crate::test_dir::new(SCRATCH);
            let root = scratch.path();
            std::fs::create_dir_all(root.join("tmp")).unwrap();
            let temp = temp.map_or_else(|| root.join("tmp").into_os_string(), Into::into);
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env_clear()
                .current_dir(root)
                .env(CHILD, i.to_string())
                .env("HOME", root.join("home"))
                .env("TMPDIR", &temp)
                .env("XDG_RUNTIME_DIR", runtime);
            if let Some(resume) = resume {
                command.env(crate::RESUME_ENV, resume);
            }
            let status = command.status().unwrap();
            if !status.success() {
                wrong.push(format!("XDG_RUNTIME_DIR={runtime:?} TMPDIR={temp:?} resume {resume:?}: {status}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn files_are_written_once() {
        let scratch = crate::test_dir::new("session-files-");
        let dir = scratch.path();
        let (config, data, runtime) = (dir.join("config"), dir.join("data"), dir.join("run"));
        // Others are given the choices kept in the config folder given.
        std::fs::create_dir_all(config.join("olo")).unwrap();
        std::fs::write(config.join("olo/default-apps.list"), "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
        let first = write_files(&config, &data, &runtime).unwrap();
        assert!(std::fs::read_to_string(config.join("olo-mimeapps.list")).unwrap().contains("\nx-test/chosen=chosen.desktop;\n"));
        assert!(first.unit && first.portals);
        let again = write_files(&config, &data, &runtime).unwrap();
        assert!(!again.unit && !again.portals);
        let unit = std::fs::read_to_string(config.join("systemd/user/olo-session.target")).unwrap();
        assert!(unit.contains("BindsTo=graphical-session.target"));
        let conf = std::fs::read_to_string(config.join("xdg-desktop-portal/olo-portals.conf")).unwrap();
        assert!(conf.starts_with("# Written") && conf.contains("default=none") && conf.contains("ScreenCast=olo") && conf.contains("Settings=olo"));
        // Every interface the portal has is named (none falls to GNOME's).
        for iface in [
            "Access",
            "Account",
            "AppChooser",
            "Background",
            "Clipboard",
            "DynamicLauncher",
            "Email",
            "FileChooser",
            "GlobalShortcuts",
            "Inhibit",
            "InputCapture",
            "Lockdown",
            "Notification",
            "Print",
            "RemoteDesktop",
            "ScreenCast",
            "Screenshot",
            "Secret",
            "Settings",
            "Usb",
            "Wallpaper",
        ] {
            assert!(conf.contains(&format!("\norg.freedesktop.impl.portal.{iface}=")), "{iface}");
        }
        let secrets = std::fs::read_to_string(data.join("xdg-desktop-portal/portals/olo-secrets.portal")).unwrap();
        assert!(conf.contains("\norg.freedesktop.impl.portal.Secret=olo-secrets\n") && secrets.contains("DBusName=org.freedesktop.secrets\nInterfaces=org.freedesktop.impl.portal.Secret;"));
        let backend = std::fs::read_to_string(data.join("xdg-desktop-portal/portals/olo.portal")).unwrap();
        assert!(backend.contains("DBusName=org.freedesktop.impl.portal.desktop.olo"));
        // What the config sends to Olo's backend, it says it has.
        for line in conf.lines().filter(|l| l.ends_with("=olo")) {
            let iface = line.trim_end_matches("=olo");
            assert!(backend.contains(&format!("{iface};")), "{iface}");
        }
        assert_eq!(std::fs::read_to_string(gio_drop_in_path(&runtime)).unwrap().lines().filter(|l| l.starts_with("Environment=GIO_USE_")).count(), 2);
        let drop_in = std::fs::read_to_string(portal_drop_in(&runtime)).unwrap();
        assert!(drop_in.contains("[Service]\nEnvironment=XDG_CURRENT_DESKTOP=Olo\n"));
    }

    #[test]
    fn dconf_is_olo_s_while_it_runs() {
        let text = dconf_service(Path::new("/home/u/.local/bin"));
        assert_eq!(text, "[D-BUS Service]\nName=ca.desrt.dconf\nExec=/home/u/.local/bin/olo-dconf\n");
        assert_eq!(dconf_service_path(Path::new("/run/user/1000")), Path::new("/run/user/1000/dbus-1/services/ca.desrt.dconf.service"));
    }

    #[test]
    fn tracker_is_the_file_manager_while_it_runs() {
        let text = file_manager_service(Path::new("/home/u/.local/bin"));
        assert_eq!(text, "[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=/home/u/.local/bin/olo-tracker --file-manager\n");
        assert_eq!(file_manager_service_path(Path::new("/run/user/1000")), Path::new("/run/user/1000/dbus-1/services/org.freedesktop.FileManager1.service"));
        assert_eq!(keyring_service_path(Path::new("/run/user/1000")), Path::new("/run/user/1000/dbus-1/services/org.freedesktop.secrets.service"));
        assert_eq!(keyring_service(Path::new("/home/me/.local/bin")), "[D-BUS Service]\nName=org.freedesktop.secrets\nExec=/home/me/.local/bin/olo-secrets --activated\n");
    }

    #[test]
    fn others_open_files_in_olo() {
        let scratch = crate::test_dir::new("session-others-");
        let dir = scratch.path();
        let choices = dir.join("default-apps.list");
        let (bin, config, apps) = (dir.join("bin"), dir.join("config"), dir.join("applications"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(bin.join("olo-viewer"), "").unwrap();
        // Another app's entry, one we wrote for an app no longer there, and
        // the person's own that happens to start "olo.".
        std::fs::write(apps.join("okular.desktop"), "[Desktop Entry]\nType=Application\nName=Okular\nMimeType=application/pdf;\n").unwrap();
        std::fs::write(apps.join("olo.tracker.desktop"), format!("[Desktop Entry]\nType=Application\nName=Tracker\nMimeType=inode/directory;\n{}\n", olo_xdg::open::WRITTEN)).unwrap();
        std::fs::write(apps.join("olo.mine.desktop"), "[Desktop Entry]\nType=Application\nName=Mine\n").unwrap();
        open_for_others(&bin, &config, &apps, &choices).unwrap();
        assert!(apps.join("olo.viewer.desktop").is_file() && apps.join("olo.mine.desktop").is_file());
        assert!(!apps.join("olo.tracker.desktop").exists());
        let cache = std::fs::read_to_string(apps.join("mimeinfo.cache")).unwrap();
        let defaults = std::fs::read_to_string(config.join("olo-mimeapps.list")).unwrap();
        if !olo_xdg::mime::known().is_empty() {
            assert!(cache.contains("\napplication/pdf=okular.desktop;olo.viewer.desktop;\n"), "{cache}");
            assert!(!cache.contains("inode/directory"));
            assert!(defaults.contains("\napplication/pdf=olo.viewer.desktop;\n"));
        }
        // No Chrome, no browser offered; once it is installed, it is.
        assert!(!apps.join("olo-mimeapps.list").exists());
        std::fs::write(apps.join(olo_xdg::open::CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\n").unwrap();
        open_for_others(&bin, &config, &apps, &choices).unwrap();
        let offer = std::fs::read_to_string(apps.join("olo-mimeapps.list")).unwrap();
        assert!(offer.contains("\nx-scheme-handler/https=google-chrome.desktop;\n") && !defaults.contains("x-scheme-handler"));
    }

    /// The person's copy of their choices for others stays as it is when
    /// their list of choices can't be read (not UTF-8, too long, not
    /// theirs to read). It became Olo's own defaults, the person's choices
    /// gone from it.
    #[test]
    fn a_list_that_cant_be_read_leaves_the_copy_for_others() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("session-unread-");
        let dir = scratch.path();
        let (bin, config, apps) = (dir.join("bin"), dir.join("config"), dir.join("applications"));
        let choices = olo_xdg::open::choices_file_in(&config);
        for folder in [&bin, &apps, &choices.parent().unwrap().to_owned()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(bin.join("olo-viewer"), "").unwrap();
        let mirror = config.join("olo-mimeapps.list");
        let theirs = "[Default Applications]\nx-test/a=chosen.desktop;\n";
        // SAFETY: a plain system call.
        let root = unsafe { libc::geteuid() } == 0;
        for (case, bytes) in [("not UTF-8", b"\xff".to_vec()), ("too long", vec![b'#'; (4 << 20) + 1]), ("not theirs to read", b"[Default Applications]\n".to_vec())] {
            if root && case == "not theirs to read" {
                continue;
            }
            std::fs::write(&mirror, theirs).unwrap();
            std::fs::write(&choices, &bytes).unwrap();
            let mode = if case == "not theirs to read" { 0o000 } else { 0o644 };
            std::fs::set_permissions(&choices, std::fs::Permissions::from_mode(mode)).unwrap();
            open_for_others(&bin, &config, &apps, &choices).unwrap();
            std::fs::set_permissions(&choices, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(std::fs::read_to_string(&mirror).unwrap(), theirs, "{case}");
        }
    }

    /// The copy of the person's choices for others, kept as a link (to a
    /// dotfiles folder), is written through it, as Default Apps writes
    /// it: the link stays, and the file it names gets the copy. It was
    /// replaced by a file of its own.
    #[test]
    fn a_copy_kept_as_a_link_stays_one() {
        let scratch = crate::test_dir::new("session-linked-copy-");
        let dir = scratch.path();
        let (bin, config, apps, dotfiles) = (dir.join("bin"), dir.join("config"), dir.join("applications"), dir.join("dotfiles"));
        let choices = olo_xdg::open::choices_file_in(&config);
        for folder in [&bin, &apps, &dotfiles, &choices.parent().unwrap().to_owned()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(bin.join("olo-viewer"), "").unwrap();
        std::fs::write(&choices, "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
        let (mirror, kept) = (config.join("olo-mimeapps.list"), dotfiles.join("olo-mimeapps.list"));
        std::fs::write(&kept, "[Default Applications]\n").unwrap();
        std::os::unix::fs::symlink(&kept, &mirror).unwrap();
        open_for_others(&bin, &config, &apps, &choices).unwrap();
        let linked = mirror.symlink_metadata().unwrap().file_type().is_symlink();
        let text = std::fs::read_to_string(&kept).unwrap();
        assert!(linked && text.contains("\nx-test/chosen=chosen.desktop;\n"), "still a link {linked}, the file it names: {text:?}");
    }

    /// A copy kept as a link is written only to a file of its own: never
    /// through a link to a list other programs read (the person's
    /// `mimeapps.list`, `defaults.list`, another desktop's in a folder
    /// that can't be listed, through two links, or a system folder's
    /// `mimeapps.list`), which it replaced for every desktop. Nor is a
    /// plain copy written where its folder can be searched but not listed,
    /// as another desktop's list there, unseen, may be a link to it; nor
    /// is a FIFO put in its file's place meanwhile replaced.
    #[test]
    fn a_copy_that_names_another_list_is_left_as_it_is() {
        use std::os::unix::{
            ffi::OsStrExt as _,
            fs::{FileTypeExt as _, PermissionsExt as _},
        };
        const THEIRS: &str = "the person's mimeapps.list";
        const DEFAULTS: &str = "defaults.list";
        const UNLISTED: &str = "a desktop's list in a folder that can't be listed, through two links";
        const OTHER_ROOT: &str = "a mimeapps.list of another root";
        const PLAIN: &str = "a plain copy another desktop's list links to, in a folder that can't be listed";
        const FIFO: &str = "its file a FIFO meanwhile";
        let mut wrong = Vec::new();
        for case in [THEIRS, DEFAULTS, UNLISTED, OTHER_ROOT, PLAIN, FIFO] {
            let scratch = crate::test_dir::new("session-aliased-copy-");
            let dir = scratch.path();
            let (bin, config, apps, dotfiles) = (dir.join("bin"), dir.join("config"), dir.join("applications"), dir.join("dotfiles"));
            let choices = olo_xdg::open::choices_file_in(&config);
            for folder in [&bin, &apps, &dotfiles, &dir.join("sysconf"), &choices.parent().unwrap().to_owned()] {
                std::fs::create_dir_all(folder).unwrap();
            }
            std::fs::write(bin.join("olo-viewer"), "").unwrap();
            std::fs::write(&choices, "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
            let theirs = match case {
                DEFAULTS => apps.join("defaults.list"),
                UNLISTED => config.join("kde-mimeapps.list"),
                OTHER_ROOT => dir.join("sysconf/mimeapps.list"),
                // (A desktop no environment names, so only a listing could
                // find its list.)
                PLAIN => config.join("x-test-mimeapps.list"),
                _ => config.join("mimeapps.list"),
            };
            let their_text = "[Default Applications]\nx-scheme-handler/http=firefox.desktop;\n[Added Associations]\ntext/plain=gedit.desktop;\n";
            let (mirror, kept) = (config.join("olo-mimeapps.list"), dotfiles.join("olo-mimeapps.list"));
            std::fs::write(&kept, "[Default Applications]\n").unwrap();
            if case == PLAIN {
                std::fs::write(&mirror, their_text).unwrap();
                std::os::unix::fs::symlink(&mirror, &theirs).unwrap();
            } else {
                std::fs::write(&theirs, their_text).unwrap();
                let names = match case {
                    FIFO => kept.clone(),
                    UNLISTED => {
                        let hop = dotfiles.join("hop.list");
                        std::os::unix::fs::symlink(&theirs, &hop).unwrap();
                        hop
                    }
                    _ => theirs.clone(),
                };
                std::os::unix::fs::symlink(&names, &mirror).unwrap();
            }
            let fifo = || {
                std::fs::remove_file(&kept).unwrap();
                let name = std::ffi::CString::new(kept.as_os_str().as_bytes()).unwrap();
                // SAFETY: a NUL-terminated path in the test's own folder.
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            };
            let mode = |mode| std::fs::set_permissions(&config, std::fs::Permissions::from_mode(mode)).unwrap();
            if case == UNLISTED || case == PLAIN {
                mode(0o300);
            }
            let done = open_for_others_with(&bin, &config, &apps, &choices, || {
                if case == FIFO {
                    fifo();
                }
            });
            mode(0o700);
            done.unwrap();
            let linked = case == PLAIN || mirror.symlink_metadata().unwrap().file_type().is_symlink();
            let left = std::fs::read_to_string(&theirs).unwrap() == their_text;
            let still_fifo = case != FIFO || kept.symlink_metadata().unwrap().file_type().is_fifo();
            if !(linked && left && still_fifo) {
                wrong.push(format!("{case}: still a link {linked}, theirs as it was {left}, the FIFO still there {still_fifo}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The copy of the person's choices for others is written only while
    /// their lists are where they were held: none is made where their own
    /// kinds became a link to it meanwhile, nor in either profile when
    /// their config folder is switched to another, even when both
    /// profiles' `olo/` are one folder. It was made, becoming their kinds,
    /// giving another profile this one's choices, or going into a profile
    /// no longer theirs.
    #[test]
    fn the_copy_for_others_goes_only_where_the_lists_were_held() {
        use std::os::unix::fs::symlink;
        let mut wrong = Vec::new();
        for case in ["kinds made a link to the copy", "the profile switched", "the profile switched to one sharing olo/"] {
            let scratch = crate::test_dir::new("session-held-copy-");
            let dir = scratch.path();
            let (bin, apps, one, other, shared) = (dir.join("bin"), dir.join("applications"), dir.join("one"), dir.join("other"), dir.join("shared"));
            for folder in [&bin, &apps, &one, &other, &shared] {
                std::fs::create_dir_all(folder).unwrap();
            }
            for profile in [&one, &other] {
                if case == "the profile switched to one sharing olo/" {
                    symlink(&shared, profile.join("olo")).unwrap();
                } else {
                    std::fs::create_dir(profile.join("olo")).unwrap();
                }
            }
            let switched = case != "kinds made a link to the copy";
            let config = if switched { dir.join("config") } else { one.clone() };
            if switched {
                symlink(&one, &config).unwrap();
            }
            std::fs::write(bin.join("olo-viewer"), "").unwrap();
            let (choices, kinds) = (olo_xdg::open::choices_file_in(&config), olo_xdg::mime::own_kinds_file_in(&config));
            std::fs::write(&choices, "[Default Applications]\nx-test/a=chosen.desktop;\n").unwrap();
            open_for_others_with(&bin, &config, &apps, &choices, || {
                if switched {
                    std::fs::remove_file(&config).unwrap();
                    symlink(&other, &config).unwrap();
                } else {
                    symlink(config.join("olo-mimeapps.list"), &kinds).unwrap();
                }
            })
            .unwrap();
            let made = [&one, &other].map(|profile| profile.join("olo-mimeapps.list").exists());
            let kinds_kept = switched || (kinds.symlink_metadata().unwrap().file_type().is_symlink() && !kinds.exists());
            if made != [false, false] || !kinds_kept {
                wrong.push(format!("{case}: the copy made in each profile {made:?}, the kinds still a link to nothing {kinds_kept}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The applications folder's `mimeinfo.cache` is left as it was when
    /// the folder, or one in it, can't be read whole, so GIO still finds
    /// the apps it names. It was made again from what could be read: the
    /// unread folder's apps, or all of them, went from it.
    #[test]
    fn a_cache_that_cant_be_made_whole_is_left_as_it_was() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: a plain system call.
        if unsafe { libc::geteuid() } == 0 {
            return; // (Root reads any folder.)
        }
        let mut wrong = Vec::new();
        for case in ["the applications folder 0300", "a subfolder not theirs to read"] {
            let scratch = crate::test_dir::new("session-cache-unread-");
            let dir = scratch.path();
            let (bin, config, apps, choices) = (dir.join("bin"), dir.join("config"), dir.join("applications"), dir.join("default-apps.list"));
            let sub = apps.join("sub");
            for folder in [&bin, &sub] {
                std::fs::create_dir_all(folder).unwrap();
            }
            std::fs::write(bin.join("olo-viewer"), "").unwrap();
            std::fs::write(apps.join("top.desktop"), "[Desktop Entry]\nType=Application\nName=Top\nMimeType=x-test/top;\n").unwrap();
            std::fs::write(sub.join("low.desktop"), "[Desktop Entry]\nType=Application\nName=Low\nMimeType=x-test/low;\n").unwrap();
            open_for_others(&bin, &config, &apps, &choices).unwrap();
            let cache = apps.join("mimeinfo.cache");
            let made = std::fs::read_to_string(&cache).unwrap();
            let (unread, mode) = if case == "the applications folder 0300" { (&apps, 0o300) } else { (&sub, 0o000) };
            std::fs::set_permissions(unread, std::fs::Permissions::from_mode(mode)).unwrap();
            let run = open_for_others(&bin, &config, &apps, &choices).map_err(|e| e.to_string());
            std::fs::set_permissions(unread, std::fs::Permissions::from_mode(0o700)).unwrap();
            let now = std::fs::read_to_string(&cache).unwrap();
            if run.is_err() || now != made || !made.contains("\nx-test/low=sub-low.desktop;\n") {
                wrong.push(format!("{case}: set up {run:?}, the cache {now:?}, made first {made:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A `mimeinfo.cache` that can't be written (a folder in its place)
    /// leaves the rest set up: the copy of the person's choices for others
    /// and the browser offered. Setting up stopped at the cache, and both
    /// stayed as they were.
    #[test]
    fn a_cache_that_cant_be_written_leaves_the_rest_set_up() {
        let scratch = crate::test_dir::new("session-cache-folder-");
        let dir = scratch.path();
        let (bin, config, apps, choices) = (dir.join("bin"), dir.join("config"), dir.join("applications"), dir.join("default-apps.list"));
        for folder in [&bin, &apps] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(bin.join("olo-viewer"), "").unwrap();
        open_for_others(&bin, &config, &apps, &choices).unwrap();
        std::fs::remove_file(apps.join("mimeinfo.cache")).unwrap();
        std::fs::create_dir(apps.join("mimeinfo.cache")).unwrap();
        std::fs::write(&choices, "[Default Applications]\nx-test/new=new.desktop;\n").unwrap();
        std::fs::write(apps.join(olo_xdg::open::CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\n").unwrap();
        let run = open_for_others(&bin, &config, &apps, &choices).map_err(|e| e.to_string());
        let copy = std::fs::read_to_string(config.join("olo-mimeapps.list")).unwrap_or_default();
        let offer = std::fs::read_to_string(apps.join("olo-mimeapps.list")).unwrap_or_default();
        let set_up = (copy.contains("\nx-test/new=new.desktop;\n"), offer.contains("\nx-scheme-handler/https=google-chrome.desktop;\n"));
        assert!(run.is_ok() && set_up == (true, true), "set up {run:?}, the copy with the new choice and the browser offered {set_up:?}");
    }

    /// Others are set up from the choices given, past a FIFO where the
    /// mirror or an old entry of Olo's would be, without waiting on it.
    #[test]
    fn others_are_set_up_past_a_fifo_from_the_choices_given() {
        let fifo = |path: &Path| {
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the name is NUL-terminated and the test's own.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        let scratch = crate::test_dir::new("session-others-fifo-");
        let dir = scratch.path().to_owned();
        let (bin, config, apps, choices) = (dir.join("bin"), dir.join("config"), dir.join("applications"), dir.join("default-apps.list"));
        for d in [&bin, &config, &apps] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(bin.join("olo-viewer"), "").unwrap();
        fifo(&config.join("olo-mimeapps.list"));
        fifo(&apps.join("olo.gone.desktop"));
        std::fs::write(&choices, "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let (b, c, a) = (bin.clone(), config.clone(), apps.clone());
        std::thread::spawn(move || done.send(open_for_others(&b, &c, &a, &choices).map_err(|e| e.to_string())));
        let set_up = finished.recv_timeout(std::time::Duration::from_secs(75)).expect("hang guard: set up waited on a FIFO");
        assert_eq!(set_up, Ok(()));
        let mirror = config.join("olo-mimeapps.list");
        assert!(mirror.symlink_metadata().unwrap().is_file(), "the mirror is a file again");
        assert!(std::fs::read_to_string(&mirror).unwrap().contains("\nx-test/chosen=chosen.desktop;\n"), "the choices given");
    }

    /// The session's setup goes under the home folder when the XDG folders
    /// given aren't absolute (empty, or relative to where it started).
    #[test]
    fn xdg_folders_that_arent_absolute_give_way_to_the_home_folder() {
        const CHILD: &str = "OLO_TEST_SESSION_HOMES";
        if let Some(home) = std::env::var_os(CHILD).map(PathBuf::from) {
            assert_eq!(homes(), Some((home.join(".config"), home.join(".local/share"))));
            return;
        }
        let scratch = crate::test_dir::new("session-homes-");
        let home = scratch.path().join("home");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env_clear()
            .current_dir(scratch.path())
            .env(CHILD, &home)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", "config")
            .env("XDG_DATA_HOME", "")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn a_bad_browser_offer_does_not_stop_session_association_setup() {
        let dir = crate::test_dir::new("session-browser-offer-");
        let bin = dir.path().join("bin");
        let config = dir.path().join("config");
        let apps = dir.path().join("applications");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(apps.join(olo_xdg::open::CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\nExec=google-chrome %U\n").unwrap();
        let offer = apps.join("olo-mimeapps.list");
        let invalid = b"[Default Applications]\ntext/html=\xff.desktop;\n";
        std::fs::write(&offer, invalid).unwrap();
        open_for_others(&bin, &config, &apps, &dir.path().join("default-apps.list")).unwrap();
        assert_eq!(std::fs::read(&offer).unwrap(), invalid);
        assert!(std::fs::read_to_string(config.join("olo-mimeapps.list")).unwrap().contains("[Default Applications]"));
    }

    /// pbcopy and pbpaste are Olo's, beside them, unless the person has
    /// their own.
    #[test]
    fn pbcopy_and_pbpaste_named() {
        let scratch = crate::test_dir::new("session-pb-");
        let bin = scratch.path().to_owned();
        std::fs::write(bin.join("olo-pbcopy"), "").unwrap();
        std::fs::write(bin.join("olo-pbpaste"), "").unwrap();
        std::fs::write(bin.join("pbpaste"), "mine").unwrap();
        command_names(&bin);
        command_names(&bin);
        assert_eq!(std::fs::read_link(bin.join("pbcopy")).unwrap(), Path::new("olo-pbcopy"));
        assert_eq!(std::fs::read_to_string(bin.join("pbpaste")).unwrap(), "mine");
    }
}
