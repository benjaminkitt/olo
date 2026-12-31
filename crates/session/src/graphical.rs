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

use olo_system::keyring_prompt::{PRIVATE_NAME, SYSTEM_NAME};
use olo_xdg::dbus_service::Service;

use crate::log;

const TARGET: &str = "olo-session.target";
/// What the target was called before the rename (Tabula); a session that
/// started on that build upgrades in place with it running.
const OLD_TARGET: &str = "tabula-session.target";

/// The worker can still be waiting for D-Bus when the session ends.
/// Finish publishing a file or starting the target before teardown,
/// and let no later write bring it back.
enum Login {
    Running,
    Unverified,
    Ending,
}

fn login() -> std::sync::MutexGuard<'static, Login> {
    static LOGIN: std::sync::Mutex<Login> = std::sync::Mutex::new(Login::Running);
    LOGIN.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn ending() -> bool {
    matches!(*login(), Login::Ending)
}

fn during_session<T>(publish: impl FnOnce() -> T) -> Option<T> {
    let login = login();
    matches!(*login, Login::Running).then(publish)
}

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
/// with the session (`stop`) or the login. It takes
/// `NIX_XDG_DESKTOP_PORTAL_DIR` away too: NixOS sets it for the whole
/// login, and its xdg-desktop-portal then looks for backends in that
/// folder alone, never finding `olo.portal` in the user's data folder.
const PORTAL_DROP_IN: &str = "\
# Written by olo-session while an Olo session runs: the portals read
# Olo's configuration alone (olo-portals.conf), not GNOME's too, and
# find its backend in the user's data folder on NixOS as well.
[Service]
Environment=XDG_CURRENT_DESKTOP=Olo
UnsetEnvironment=NIX_XDG_DESKTOP_PORTAL_DIR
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
    let drop_in = during_session(|| -> std::io::Result<bool> { Ok(put(&portal_drop_in(runtime), PORTAL_DROP_IN)? | put(&gio_drop_in_path(runtime), &gio_drop_in())?) }).transpose()?.unwrap_or(false);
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
    if !matches!(*login(), Login::Running) {
        return;
    }
    let Some((config, data)) = homes() else { return };
    // Seed the file associations and login items before a program can
    // ask to open a document. Only the real session runs this worker.
    if let Some(settings) = olo_kit_base::settings::current() {
        olo_xdg::experimental::set_otalk_enabled(settings.otalk_enabled());
    }
    let written = write_files(&config, &data, &crate::runtime_dir());
    if ending() {
        return;
    }
    follow_experiments(config, data);
    let written = match written {
        Ok(w) => w,
        Err(e) => return log(format!("could not set up the graphical session: {e}")),
    };
    if written.unit
        && let Err(e) = olo_system::env::reload_units()
    {
        log(format!("could not reload systemd units: {e}"));
    }
    let Some(started) = during_session(|| olo_system::env::start_unit(TARGET, true)) else { return };
    if let Err(e) = started {
        log(format!("could not start {TARGET}: {e}"));
    }
    refresh_portals(written.portals);
    if let Some(bin) = crate::exe().parent() {
        take_dconf(bin, &crate::runtime_dir());
        name_file_manager(bin, &crate::runtime_dir());
    }
    if !ending() {
        stop_gvfs();
    }
}

/// Registering the backend on upgrade does not refresh the capabilities
/// a running frontend read at login. Leave a working share alone.
fn refresh_portals(configuration_changed: bool) {
    if configuration_changed || olo_system::env::screen_cast_unavailable() {
        restart_portals();
    }
}

/// Ask a running desktop portal to read its backends again. A late start
/// belongs to this login only.
pub fn restart_portals() {
    if let Some(Err(e)) = during_session(|| olo_system::env::try_restart_unit("xdg-desktop-portal.service")) {
        log(format!("could not restart xdg-desktop-portal: {e}"));
    }
}

fn follow_experiments(config: PathBuf, data: PathBuf) {
    olo_kit_base::settings::watch_with_snapshot(move |settings, snapshot| {
        let enabled = settings.otalk_enabled();
        let changed = olo_xdg::experimental::set_otalk_enabled(enabled);
        if snapshot || changed {
            crate::skills::otalk(enabled);
        }
        if changed
            && let Some(bin) = crate::exe().parent()
            && let Err(e) = open_for_others(bin, &config, &data.join("applications"), &olo_xdg::open::choices_file_in(&config))
        {
            log(format!("could not update file associations for other programs: {e}"));
        }
    });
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

/// Olo's dconf service, in GNOME's dconf-service's place: D-Bus starts it
/// on demand, as it would GNOME's. It is named in the runtime folder's
/// services, as those below are, which the session bus reads before
/// `~/.local/share`'s and the system's (tried with dbus-broker 37: the same
/// name in both, the runtime folder's started), and which go with the
/// login, so another desktop's session later has its own again.
const DCONF: Service = Service { name: "ca.desrt.dconf", program: "olo-dconf", args: &[] };

/// Tracker for the name programs ask to show a file in its folder (Chrome's
/// Show in folder, an app's Open Containing Folder), while an Olo session
/// runs: the desktop's Tracker takes the name, but while none has it (as
/// Tracker restarts, or after an upgrade) D-Bus started the system's file
/// manager for it, GNOME's Files on Fedora, which then kept it. Tracker
/// started so (`--file-manager`) answers without a window of its own.
const FILE_MANAGER: Service = Service { name: "org.freedesktop.FileManager1", program: "olo-tracker", args: &["--file-manager"] };

/// Name Tracker for [`FILE_MANAGER`]. After the session's environment is
/// exported, so a Tracker D-Bus starts finds the session's display.
fn name_file_manager(bin: &Path, runtime: &Path) {
    if name(&FILE_MANAGER, bin, runtime) == Some(true) {
        reload_bus();
    }
}

/// `olo-secrets --activated` for the keyring's name while an Olo session
/// runs (its activated.rs): it waits for the session's olo-secrets to take
/// the name, and never starts GNOME Keyring. D-Bus started GNOME Keyring
/// (the system's description) for a program asking at login before
/// olo-secrets had the name (Token Manager's service and DiskBackup's look
/// up their keys as they start), which asked for its password, and
/// olo-secrets, finding it running, asked again for each of its keyrings
/// (Ben, 2026-11-14: "i'm being asked for my keyring password to unlock
/// it twice").
const KEYRING: Service = Service { name: "org.freedesktop.secrets", program: "olo-secrets", args: &["--activated"] };

/// The keyring's prompts, which `olo-polkit-agent` shows
/// (`olo_system::keyring_prompt`). While it doesn't have these names (it is
/// starting, restarting or stopped), D-Bus would start GTK's gcr-prompter
/// for whoever asks, which takes both and gives neither back until it ends.
/// `olo-polkit-agent --activated` waits for the session's agent instead and
/// shows nothing.
const PROMPTERS: [Service; 2] = [prompter(&["--activated", SYSTEM_NAME]), prompter(&["--activated", PRIVATE_NAME])];

const fn prompter(args: &'static [&'static str; 2]) -> Service {
    Service { name: args[1], program: "olo-polkit-agent", args }
}

/// Olo's portal backend. xdg-desktop-portal asks each backend what it can
/// do once, as it starts, so one that started before olo-portal had this
/// name (an app asked for a portal early in the login) offered no screens,
/// windows or pointer to share for the whole session. `olo-portal
/// --activated` waits for the session's, and xdg-desktop-portal with it.
const PORTAL: Service = Service { name: "org.freedesktop.impl.portal.desktop.olo", program: "olo-portal", args: &["--activated"] };

/// Name `service`'s program for the bus, where Olo has it. Whether that
/// changed anything (none: it isn't named).
fn name(service: &Service, bin: &Path, runtime: &Path) -> Option<bool> {
    if !bin.join(service.program).is_file() {
        return None;
    }
    // Keep custom activation files for prompts and the portal.
    let keep_custom = service.name == PORTAL.name || PROMPTERS.iter().any(|p| p.name == service.name);
    let named = during_session(|| if keep_custom { service.add(runtime, bin) } else { service.put(runtime, bin) })?;
    match named {
        Ok(new) => return Some(new),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && service.name == PORTAL.name => log(format!("kept the existing portal activation file at {}", service.path(runtime).display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            log(format!("left {} as it is: it isn't Olo's, so what it names may ask for the keyring's password", service.path(runtime).display()))
        }
        Err(e) => log(format!("could not name {} for {}: {e}", service.program, service.name)),
    }
    None
}

/// This session is the person's from now, on `display`: said for every
/// program to go by (`olo_xdg::session`), and Olo's programs named for
/// D-Bus. As the session starts and as it resumes after an upgrade, each
/// time before anything it starts: app_server writes the toolkits' look
/// (the bus started GNOME's dconf for that, which started gvfs: a fresh
/// Fedora 45, 2026-11-07), and the services look up their keys. What the
/// bus starts for a prompt looks for this session, so that is said first.
pub fn take_over(display: &str) {
    if let Err(e) = olo_xdg::session::mark_real(display) {
        log(format!("could not say this is the person's session ({}): {e}", olo_xdg::session::real_session_file().display()));
        if e.kind() == std::io::ErrorKind::InvalidData {
            // An earlier login may still need its services.
            *login() = Login::Unverified;
            return;
        }
    }
    if crate::exe().parent().is_some_and(|bin| name_first(bin, &crate::runtime_dir())) {
        reload_bus();
    }
}

/// Names what the bus may be asked for as soon as the session starts
/// anything. Whether that changed anything.
fn name_first(bin: &Path, runtime: &Path) -> bool {
    let mut changed = false;
    for service in [&DCONF, &KEYRING, &PORTAL].into_iter().chain(&PROMPTERS) {
        changed |= name(service, bin, runtime) == Some(true);
    }
    changed
}

fn reload_bus() {
    use std::io::ErrorKind::*;
    let Err(mut error) = olo_system::env::reload_bus_services() else { return };
    // The bus can still be coming up at login. An invalid service file
    // or a denied request won't improve on a second try.
    let transient = match &error {
        olo_system::Error::Connection(e, _) | olo_system::Error::InputOutput(e) => {
            matches!(e.kind(), Interrupted | WouldBlock | ConnectionRefused | ConnectionAborted | ConnectionReset | BrokenPipe | UnexpectedEof | NotFound)
        }
        olo_system::Error::MethodError(name, ..) => matches!(name.as_str(), "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Disconnected"),
        _ => false,
    };
    if transient {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let Err(retried) = olo_system::env::reload_bus_services() else { return };
        error = retried;
    }
    log(format!("could not reload the session bus's services: {error}"));
}

/// Settings kept in dconf go through Olo's service from now on (named,
/// if it isn't yet), and GNOME's, if it was started (an app wrote a
/// setting before Olo's was named, or a session from before), is
/// stopped, so the next change starts Olo's. By its unit's state, not
/// the bus name: just started, GNOME's hadn't taken the name yet and
/// was left running.
fn take_dconf(bin: &Path, runtime: &Path) {
    let Some(new) = name(&DCONF, bin, runtime) else { return };
    if new {
        reload_bus();
    }
    if olo_system::env::user_unit_active("dconf.service") {
        log("GNOME's dconf-service was started: stopped, Olo's answers from the next change");
        if let Err(e) = olo_system::env::start_unit("dconf.service", false) {
            log(format!("could not stop dconf.service: {e}"));
        }
    }
}

/// Give up this login's claim on the display and its D-Bus services.
/// Another login can still use those services, even if it started
/// earlier. Only the last verified logout may stop them.
fn step_down() -> bool {
    if let Err(e) = olo_xdg::session::unmark_real() {
        log(format!("could not update {}: {e}", olo_xdg::session::real_session_file().display()));
        return false;
    }
    let runtime = crate::runtime_dir();
    let services = || [&DCONF, &FILE_MANAGER, &KEYRING, &PORTAL].into_iter().chain(&PROMPTERS);
    // (Before the look at the other's mark. Where that one ends now too, it
    // empties its mark before it looks at these files: one of the two sees
    // that the other has ended.)
    for service in services() {
        if let Err(e) = service.leave(&runtime) {
            log(format!("could not say in {} that this session has ended: {e}", service.path(&runtime).display()));
        }
    }
    if olo_xdg::session::another_is_real() {
        return false;
    }
    let mut removed = false;
    for service in services() {
        match service.remove(&runtime) {
            Ok(was) => removed |= was,
            Err(e) => log(format!("could not take the program out of {}: {e}", service.path(&runtime).display())),
        }
    }
    if removed {
        reload_bus();
    }
    !olo_xdg::session::another_is_real()
}

/// End it (the portals and other session services stop with it), and
/// take away the colours GTK 4 imports while Olo runs (app_server's
/// toolkits.rs).
pub fn stop() {
    if !matches!(std::mem::replace(&mut *login(), Login::Ending), Login::Running) {
        return;
    }
    if !step_down() {
        return;
    }
    let _ = std::fs::remove_file(crate::runtime_dir().join("olo").join("gtk-4.0.css"));
    let _ = std::fs::remove_file(portal_drop_in(&crate::runtime_dir()));
    let _ = std::fs::remove_file(gio_drop_in_path(&crate::runtime_dir()));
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
        // Each case supplies XDG_RUNTIME_DIR, TMPDIR (or its own tmp
        // folder) and an optional resume record.
        let cases = [("empty runtime", "", None, None), ("relative folders", "run", Some("tmp"), None), ("empty temp", "run", Some(""), None), ("invalid resume", "run", None, Some("{"))];
        let env = |name: &str, root: &Path| {
            let (_, runtime, temp, resume) = cases.into_iter().find(|(label, ..)| *label == name).unwrap();
            let mut vars = vec![("HOME", root.join("home").into_os_string()), ("XDG_RUNTIME_DIR", runtime.into()), ("TMPDIR", temp.map_or_else(|| root.join("tmp").into_os_string(), Into::into))];
            if let Some(resume) = resume {
                vars.push((crate::RESUME_ENV, resume.into()));
            }
            vars
        };
        crate::children_tests::in_children(&cases.map(|c| c.0), env, |_, here| {
            let own_temp = here.join("tmp");
            std::fs::create_dir(&own_temp).unwrap();
            let expected = olo_xdg::runtime_dir();
            let resume = crate::take_resume();
            crate::take_runtime_dir(resume.is_some());
            let told = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default();
            let place = told.is_absolute() && (!told.starts_with(here) || told == own_temp);
            assert!(place && told == expected && told == crate::runtime_dir(), "told {told:?}, expected {expected:?}, uses {:?}", crate::runtime_dir());
        });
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
        // (NixOS's folder of backends would hide the one just written.)
        assert!(drop_in.contains("\nUnsetEnvironment=NIX_XDG_DESKTOP_PORTAL_DIR\n"));
    }

    #[test]
    fn what_the_bus_starts_while_olo_runs() {
        for (service, exec) in [(DCONF, "olo-dconf"), (FILE_MANAGER, "olo-tracker --file-manager"), (KEYRING, "olo-secrets --activated"), (PORTAL, "olo-portal --activated")] {
            assert_eq!(service.text(Path::new("/home/me/.local/bin")).unwrap(), format!("[D-BUS Service]\nName={}\nExec=/home/me/.local/bin/{exec}\n", service.name));
        }
        assert_eq!(DCONF.path(Path::new("/run/user/1000")), Path::new("/run/user/1000/dbus-1/services/ca.desrt.dconf.service"));
        // The name xdg-desktop-portal is told to ask.
        assert!(OLO_PORTAL.contains(&format!("\nDBusName={}\n", PORTAL.name)));
    }

    /// An app that asked for a portal before olo-portal was on the bus had
    /// xdg-desktop-portal offer no screens to share until the next login.
    #[test]
    fn the_portal_waits_for_olo_s_while_it_runs() {
        crate::children_tests::in_children(&["portal"], alone, |_, root| {
            let programs = programs_in(root);
            let (bin, run) = (programs.path(), root.join("run"));
            std::fs::write(bin.join("olo-portal"), "").unwrap();
            let named = || olo_xdg::dbus_service::program(&std::fs::read_to_string(PORTAL.path(&run)).unwrap_or_default());
            assert!(name_first(bin, &run));
            assert_eq!(named().as_deref(), Some("olo-portal"));
            stop();
            assert_eq!(named(), None, "another desktop's session has its own again");
        });
    }

    /// A runtime folder of its own, and a session bus that isn't there, so
    /// no real bus is told.
    fn alone(_: &str, root: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
        let bus = format!("unix:path={}", root.join("no-bus").display());
        vec![("XDG_RUNTIME_DIR", root.join("run").into()), ("DBUS_SESSION_BUS_ADDRESS", bus.into())]
    }

    /// A folder for Olo's programs, in `base` unless that is a path no D-Bus
    /// service file can have (`TMPDIR` may be any).
    fn programs_in(base: &Path) -> tempfile::TempDir {
        let base = if base.to_str().is_some_and(|b| !b.contains(['\\', '\n', '\r'])) { base } else { Path::new("/var/tmp") };
        crate::test_dir::create(base, "session-programs-", 6)
    }

    fn installed(bin: &Path) {
        std::fs::create_dir_all(bin).unwrap();
        for program in ["olo-secrets", "olo-polkit-agent"] {
            std::fs::write(bin.join(program), "").unwrap();
        }
    }

    #[test]
    fn a_late_start_cannot_name_programs_after_logout() {
        crate::children_tests::in_children(&["logout"], alone, |_, root| {
            let programs = programs_in(root);
            let (bin, run) = (programs.path(), root.join("run"));
            for service in [DCONF, FILE_MANAGER] {
                std::fs::write(bin.join(service.program), "").unwrap();
            }
            olo_xdg::session::mark_real("wayland-1").unwrap();
            name_first(bin, &run);
            stop();
            // The worker returns from starting the target after logout.
            take_dconf(bin, &run);
            name_file_manager(bin, &run);
            for service in [DCONF, FILE_MANAGER] {
                let text = std::fs::read_to_string(service.path(&run)).unwrap_or_default();
                assert_eq!(olo_xdg::dbus_service::program(&text), None, "{}", service.name);
            }
        });
    }

    #[test]
    fn a_session_bus_that_resets_the_first_connection_gets_another_request() {
        crate::children_tests::in_children(&["bus"], alone, |_, root| {
            let listener = std::os::unix::net::UnixListener::bind(root.join("no-bus")).unwrap();
            listener.set_nonblocking(true).unwrap();
            let worker = std::thread::spawn(reload_bus);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut attempts = 0;
            while !worker.is_finished() {
                assert!(std::time::Instant::now() < until, "waiting for the bus reload");
                match listener.accept() {
                    Ok((socket, _)) => {
                        drop(socket);
                        attempts += 1;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(5)),
                    Err(e) => panic!("{e}"),
                }
            }
            worker.join().unwrap();
            assert_eq!(attempts, 2);
        });
    }

    /// Without these D-Bus starts GTK's gcr-prompter whenever something
    /// asks while Olo's agent isn't there: at a first login, that window
    /// was the first one shown. The bus splits `Exec` as a shell does, so
    /// it started nothing where Olo's folder has a space in its name.
    #[test]
    fn the_keyring_s_prompts_are_olo_s_while_it_runs() {
        use std::os::unix::ffi::OsStrExt as _;
        crate::children_tests::in_children(&["Kim's programs"], alone, |folder, root| {
            let programs = programs_in(root);
            let (bin, run) = (programs.path().join(folder), root.join("run"));
            installed(&bin);
            // (One is there from a version that didn't say which session wrote it.)
            std::fs::create_dir_all(run.join("dbus-1/services")).unwrap();
            std::fs::write(PROMPTERS[0].path(&run), PROMPTERS[0].text(Path::new("/opt/old")).unwrap()).unwrap();
            assert!(name_first(&bin, &run));
            for name in ["org.gnome.keyring.SystemPrompter", "org.gnome.keyring.PrivatePrompter"] {
                let text = std::fs::read_to_string(run.join(format!("dbus-1/services/{name}.service"))).unwrap_or_default();
                let exec = text.split_once(&format!("\n[D-BUS Service]\nName={name}\nExec=")).unwrap_or_default().1;
                let words = std::process::Command::new("/bin/sh").args(["-c", &format!("printf '%s\\n' {exec}")]).output().unwrap().stdout;
                assert_eq!(String::from_utf8(words).unwrap(), format!("{}\n--activated\n{name}\n", bin.join("olo-polkit-agent").display()), "{text}");
            }
            // (It waits for nobody, whatever is where its mark was.)
            let mark = olo_xdg::session::real_session_file();
            let path = std::ffi::CString::new(mark.as_os_str().as_bytes()).unwrap();
            // SAFETY: a path that ends in a NUL.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            stop();
            for file in std::fs::read_dir(run.join("dbus-1/services")).unwrap() {
                let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
                assert_eq!(olo_xdg::dbus_service::program(&text), None, "another desktop's session has its own again");
            }
        });
    }

    /// Olo in another folder than before, on a full disk: the file that
    /// names the old one went before the new one couldn't be written, and
    /// D-Bus had GTK's again.
    #[test]
    fn what_can_t_be_named_again_keeps_its_name() {
        crate::children_tests::in_children(&["a full disk"], alone, |_, root| {
            let programs = programs_in(root);
            let (old, new, run) = (programs.path().join("old"), programs.path().join("new"), root.join("run"));
            installed(&old);
            installed(&new);
            assert!(name_first(&old, &run));
            let files = || [&KEYRING].into_iter().chain(&PROMPTERS).map(|s| std::fs::read_to_string(s.path(&run)).ok()).collect::<Vec<_>>();
            let before = files();
            // (No byte goes in a file of this process's from now on.)
            // SAFETY: plain system calls, in a process of this test's own.
            unsafe {
                assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &libc::rlimit { rlim_cur: 0, rlim_max: 0 }), 0);
            }
            assert!(!name_first(&new, &run));
            assert!(before.iter().all(Option::is_some));
            assert_eq!(files(), before);
        });
    }

    /// A prompter someone else named for the bus is theirs to keep, also
    /// where it starts Olo's own program in a way of their own.
    #[test]
    fn what_another_named_for_the_bus_stays() {
        crate::children_tests::in_children(&["another program", "Olo's, another way", "a link"], alone, |theirs, root| {
            let programs = programs_in(root);
            let (bin, run) = (programs.path(), root.join("run"));
            installed(bin);
            std::fs::create_dir_all(run.join("dbus-1/services")).unwrap();
            std::fs::write(bin.join(PORTAL.program), "").unwrap();
            let kept: Vec<_> = PROMPTERS
                .into_iter()
                .chain([PORTAL])
                .map(|service| {
                    let (path, name) = (service.path(&run), service.name);
                    let text = match theirs {
                        "another program" => format!("[D-BUS Service]\nName={name}\nExec=/usr/libexec/gcr-prompter\n"),
                        "Olo's, another way" => format!("[D-BUS Service]\nName={name}\nExec=/opt/site/olo-polkit-agent --site\nSystemdService=site-prompter.service\n"),
                        _ => service.text(bin).unwrap(),
                    };
                    if theirs == "a link" {
                        std::fs::write(root.join(name), &text).unwrap();
                        std::os::unix::fs::symlink(root.join(name), &path).unwrap();
                    } else {
                        std::fs::write(&path, &text).unwrap();
                    }
                    (path, text)
                })
                .collect();
            name_first(bin, &run);
            let keyring = || olo_xdg::dbus_service::program(&std::fs::read_to_string(KEYRING.path(&run)).unwrap());
            assert_eq!(keyring().as_deref(), Some("olo-secrets"));
            stop();
            for (path, text) in kept {
                assert_eq!(std::fs::read_to_string(&path).ok(), Some(text));
                assert_eq!(path.is_symlink(), theirs == "a link");
            }
            assert_eq!(keyring(), None);
        });
    }

    /// Logging out and in again: the session that ended last took away what
    /// the new one had named, and GTK's window was back. Also where the new
    /// one couldn't say that it is the person's. And what one of two sessions
    /// left to the other stayed when both had ended, so another desktop's
    /// programs were given Olo's.
    #[test]
    fn a_session_that_starts_as_another_ends_keeps_its_names() {
        use std::{io::BufRead as _, os::unix::fs::PermissionsExt as _, process::Stdio};
        const TEST: &str = "graphical::tests::a_session_that_starts_as_another_ends_keeps_its_names";
        const NEXT: &str = "OLO_TEST_NEXT_SESSION";
        const NAMED: &str = "the next session has named its programs";
        if started_as_olo_session(NEXT, TEST) {
            take_over("wayland-2");
            println!("\n{NAMED}");
            std::io::stdin().read_line(&mut String::new()).unwrap();
            return stop();
        }
        let cases = [
            "it has its mark",
            "it ends first",
            "it replaces an older release",
            "it cannot verify the old login",
            "its predecessor's PID was reused",
            "it can't leave its mark",
            "its mark is a link",
            "a third can't leave its mark",
        ];
        crate::children_tests::in_children(&cases, alone, |case, root| {
            // SAFETY: a plain system call.
            if case.ends_with("can't leave its mark") && unsafe { libc::geteuid() } == 0 {
                return; // (Every folder is root's to write in.)
            }
            // (This process stays an olo-session that is running, to the last.)
            std::fs::write("/proc/self/comm", "olo-session").unwrap();
            let programs = programs_in(root);
            let (bin, run) = (programs.path(), root.join("run"));
            installed(bin);
            std::fs::copy(std::env::current_exe().unwrap(), bin.join("olo-session")).unwrap();
            let named = || [&KEYRING].into_iter().chain(&PROMPTERS).map(|s| std::fs::read_to_string(s.path(&run)).unwrap()).collect::<Vec<_>>();
            let started = || named().iter().map(|text| olo_xdg::dbus_service::program(text)).collect::<Vec<_>>();
            let start = |may_mark: bool| {
                let writable = |mode| std::fs::set_permissions(&run, std::fs::Permissions::from_mode(mode)).unwrap();
                writable(if may_mark { 0o700 } else { 0o500 });
                let mut next = std::process::Command::new(bin.join("olo-session"));
                next.args(["--exact", TEST, "--nocapture"]).env(NEXT, std::process::id().to_string()).stdin(Stdio::piped()).stdout(Stdio::piped());
                let mut next = crate::spawn_just_copied(&mut next);
                let mut said = std::io::BufReader::new(next.stdout.take().unwrap()).lines().map(Result::unwrap);
                assert!(said.any(|line| line == NAMED));
                writable(0o700);
                let names = named();
                if case != "it cannot verify the old login" {
                    assert!(names.iter().all(|text| text.starts_with(&format!("# Written by olo-session {} ", next.id()))), "{names:?}");
                }
                (next, said)
            };
            let end = |(mut next, said): (std::process::Child, _)| {
                drop(next.stdin.take());
                assert!(next.wait().unwrap().success());
                drop(said);
            };

            name_first(bin, &run);
            let olo_s = started();
            assert!(olo_s.iter().all(Option::is_some));
            let mark = olo_xdg::session::real_session_file();
            if matches!(case, "it replaces an older release" | "it cannot verify the old login") {
                let pid = std::process::id();
                std::fs::write(&mark, format!("wayland-1\n{pid}\n")).unwrap();
                if case == "it cannot verify the old login" {
                    let before = named();
                    let next = start(true);
                    let during = named();
                    end(next);
                    assert_eq!(during, before);
                    assert_eq!(named(), before);
                    assert_eq!(std::fs::read_to_string(&mark).unwrap(), format!("wayland-1\n{pid}\n"));
                    return;
                }
                std::fs::write(run.join("olo-session-wayland-1.pid"), pid.to_string()).unwrap();
            } else {
                olo_xdg::session::mark_real("wayland-1").unwrap();
            }
            let marks = case != "it can't leave its mark";
            let next = start(marks);
            if case == "its predecessor's PID was reused" {
                let list = mark.with_extension("logins");
                let saved = std::fs::read_to_string(&list).unwrap();
                let (_, active) = saved.split_once('\n').unwrap();
                std::fs::write(&list, format!("{} 1 wayland-1\n{active}", std::process::id())).unwrap();
                end(next);
                assert_eq!(olo_xdg::session::real_display(), None, "an unrelated login inherited the earlier mark");
                return;
            }
            if marks {
                // (Both started at once, and this one's was the last to come.)
                PROMPTERS[0].add(&run, bin).unwrap();
            }
            if case == "its mark is a link" {
                std::fs::rename(&mark, root.join("mark")).unwrap();
                std::os::unix::fs::symlink(root.join("mark"), &mark).unwrap();
                assert_eq!(olo_xdg::session::real_display(), None);
            }
            let names = named();
            let shared = [run.join("olo/gtk-4.0.css"), run.join(olo_xdg::legacy::OLD).join("gtk-4.0.css"), portal_drop_in(&run), gio_drop_in_path(&run)];
            for path in &shared {
                put(path, "for both logins").unwrap();
            }
            if matches!(case, "it ends first" | "it replaces an older release") {
                end(next);
                assert_eq!(olo_xdg::session::real_display().as_deref(), Some("wayland-1"));
                assert_eq!(std::fs::read_to_string(&mark).unwrap(), format!("wayland-1\n{}\n", std::process::id()));
                assert_eq!(started(), olo_s, "the second logout took the first login's bus names");
                assert!(shared.iter().all(|path| path.is_file()), "the second logout tore down the first login");
                stop();
                assert_eq!(olo_xdg::session::real_display(), None);
                assert_eq!(started(), [None, None, None]);
                assert!(shared.iter().all(|path| !path.exists()));
                return;
            }
            stop();
            if marks && case != "its mark is a link" {
                assert!(shared.iter().all(|path| path.is_file()), "the first logout tore down the new session");
            }
            assert_eq!([&named()[..1], &named()[2..]], [&names[..1], &names[2..]]);
            assert_eq!(started()[1], if case == "its mark is a link" { None } else { olo_s[1].clone() });
            assert_eq!(std::fs::read_to_string(&mark).unwrap(), if marks { format!("wayland-2\n{}\n", next.0.id()) } else { String::new() });

            if case == "a third can't leave its mark" {
                let third = start(false);
                let names = named();
                end(next);
                assert_eq!(named(), names);
                end(third);
            } else {
                end(next);
            }
            assert_eq!(started(), [None, None, None], "another desktop's session has its own again");
            assert!(shared.iter().all(|path| !path.exists()), "the last logout left the graphical session set up");
        });
    }

    /// Whether this process is the copy of `test`'s program, named
    /// olo-session, that `test` started with its process id in `child`: never
    /// by a value the test run inherited.
    fn started_as_olo_session(child: &str, test: &str) -> bool {
        std::env::var(child).is_ok_and(|by| by == std::os::unix::process::parent_id().to_string())
            && std::env::args().skip(1).eq(["--exact", test, "--nocapture"])
            && crate::exe().file_name().is_some_and(|name| name == "olo-session")
    }

    /// From a version that didn't name them: a service the upgrade starts,
    /// or asks to become its new version, had GTK's window open when it
    /// asked for the password first.
    #[test]
    fn an_upgrade_names_the_prompts_before_it_starts_a_service() {
        use std::os::{fd::IntoRawFd as _, unix::net::UnixListener};
        const TEST: &str = "graphical::tests::an_upgrade_names_the_prompts_before_it_starts_a_service";
        const CHILD: &str = "OLO_TEST_NAMED_FIRST";
        if started_as_olo_session(CHILD, TEST) {
            let socket = |name: &str| UnixListener::bind(name).unwrap().into_raw_fd();
            let mut agent = crate::Child::started(vec!["olo-polkit-agent".into()], 0);
            agent.held = Some(crate::Held::GaveUp);
            let state = serde_json::json!({
                "display": "sample",
                "wayland_fd": socket("sample"),
                "ipc_fd": socket("olo-sample.sock"),
                "lock_fd": std::fs::File::create("sample.lock").unwrap().into_raw_fd(),
                "server": crate::Child::started(vec!["olo-app-server".into()], 0),
                "shell": [agent],
                "backend": ["--tty-udev"],
            });
            let session = crate::Session::resume(serde_json::from_value(state).unwrap(), Ok(None));
            assert_eq!(crate::wait_status(session.shell[0].pid, crate::children_tests::HANG_GUARD), Some(0), "the agent was started first");
            return;
        }
        let dir = programs_in(&crate::test_dir::root());
        let root = dir.path();
        std::fs::copy(std::env::current_exe().unwrap(), root.join("olo-session")).unwrap();
        // In the agent's place, a script that says whether both names' files are there.
        let agent = root.join("olo-polkit-agent");
        std::fs::write(&agent, "#!/bin/sh\ncd \"$XDG_RUNTIME_DIR/dbus-1/services\" && [ -f org.gnome.keyring.SystemPrompter.service ] && [ -f org.gnome.keyring.PrivatePrompter.service ]\n").unwrap();
        std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let mut child = std::process::Command::new(root.join("olo-session"));
        child
            .current_dir(root)
            .env_clear()
            .envs([("HOME", root), ("XDG_RUNTIME_DIR", root), ("TMPDIR", root)])
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=absent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=absent")
            .env("OLO_REALTIME", "0")
            .env("OLO_NO_WAYLAND_PROXY", "1")
            .env(CHILD, std::process::id().to_string())
            .args(["--exact", TEST, "--nocapture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::children_tests::passed(crate::spawn_just_copied(&mut child)).unwrap();
    }

    /// Asked while olo-portal was left stopped, xdg-desktop-portal had
    /// none of what it does, also once it ran again.
    #[test]
    fn the_portals_start_again_with_olo_portal() {
        use std::os::{fd::IntoRawFd as _, unix::net::UnixListener};
        const TEST: &str = "graphical::tests::the_portals_start_again_with_olo_portal";
        const CHILD: &str = "OLO_TEST_PORTAL_AGAIN";
        struct Systemd(std::sync::mpsc::Sender<String>);
        #[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
        impl Systemd {
            fn try_restart_unit(&self, name: String, _mode: &str) -> zbus::zvariant::OwnedObjectPath {
                self.0.send(name).unwrap();
                zbus::zvariant::ObjectPath::from_static_str_unchecked("/job").into()
            }
        }
        if started_as_olo_session(CHILD, TEST) {
            let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
            let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
            std::thread::spawn(move || zbus::block_on(bus.run()));
            let (tx, restarted) = std::sync::mpsc::channel();
            let builder = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().name("org.freedesktop.systemd1").unwrap();
            let _systemd = builder.serve_at("/org/freedesktop/systemd1", Systemd(tx)).unwrap().build().unwrap();

            // A frontend left over from a login with no activation file
            // can report source types yet still have no cursor modes.
            struct Frontend(std::sync::Arc<std::sync::atomic::AtomicBool>);
            #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
            impl Frontend {
                #[zbus(property, name = "version")]
                fn version(&self) -> u32 {
                    if self.0.load(std::sync::atomic::Ordering::Acquire) { 5 } else { 0 }
                }
                #[zbus(property, name = "AvailableSourceTypes")]
                fn available_source_types(&self) -> u32 {
                    3
                }
                #[zbus(property, name = "AvailableCursorModes")]
                fn available_cursor_modes(&self) -> u32 {
                    if self.version() == 0 { 0 } else { 7 }
                }
            }
            refresh_portals(false);
            assert!(restarted.try_recv().is_err(), "the frontend is not running");
            let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _frontend = zbus::blocking::connection::Builder::address(address.as_str())
                .unwrap()
                .name("org.freedesktop.portal.Desktop")
                .unwrap()
                .serve_at("/org/freedesktop/portal/desktop", Frontend(ready.clone()))
                .unwrap()
                .build()
                .unwrap();
            refresh_portals(false);
            assert_eq!(restarted.try_recv().as_deref(), Ok("xdg-desktop-portal.service"));
            ready.store(true, std::sync::atomic::Ordering::Release);
            refresh_portals(false);
            assert!(restarted.try_recv().is_err(), "the frontend already offers screen sharing");
            let socket = |name: &str| UnixListener::bind(name).unwrap().into_raw_fd();
            let left = |program: &str| {
                let mut c = crate::Child::started(vec![program.into()], 0);
                c.held = Some(crate::Held::Stopped);
                c
            };
            let state = serde_json::json!({
                "display": "sample",
                "wayland_fd": socket("sample"),
                "ipc_fd": socket("olo-sample.sock"),
                "lock_fd": std::fs::File::create("sample.lock").unwrap().into_raw_fd(),
                "server": crate::Child::started(vec!["olo-app-server".into()], 0),
                "shell": [],
                "backend": ["--tty-udev"],
            });
            let mut session = crate::Session::resume(serde_json::from_value(state).unwrap(), Ok(None));
            session.shell = vec![left("olo-pool"), left("olo-portal")];
            session.start_service("olo-pool").unwrap();
            session.start_service("olo-portal").unwrap();
            assert_eq!(restarted.recv_timeout(crate::children_tests::HANG_GUARD).as_deref(), Ok("xdg-desktop-portal.service"));
            assert!(restarted.try_recv().is_err(), "once, for olo-portal alone");

            // Restart requested before the old portal is reaped must
            // refresh the frontend once the replacement starts.
            let pid = |s: &crate::Session, name: &str| s.services().into_iter().find(|c| c.program == name).unwrap().pid;
            let old = pid(&session, "olo-portal");
            assert!(old > 1);
            // SAFETY: the private script exits immediately. Keep it our
            // unreaped child until Restart has signaled it.
            unsafe {
                let mut info = std::mem::zeroed();
                assert_eq!(libc::waitid(libc::P_PID, old as _, &mut info, libc::WEXITED | libc::WNOWAIT), 0);
            }
            session.restart_service("olo-portal").unwrap();
            session.reap_matching(old);
            let new = pid(&session, "olo-portal");
            assert!(new > 1 && new != old);
            let wait = std::time::Duration::from_secs(20);
            assert_eq!(crate::wait_status(new, wait), Some(0));
            assert_eq!(crate::wait_status(pid(&session, "olo-pool"), wait), Some(0));
            assert_eq!(restarted.recv_timeout(wait).as_deref(), Ok("xdg-desktop-portal.service"));
            return;
        }
        // (A bus address says this path as it is.)
        let dir = crate::test_dir::create(Path::new("/var/tmp"), "session-portal-", 6);
        let root = dir.path();
        std::fs::copy(std::env::current_exe().unwrap(), root.join("olo-session")).unwrap();
        for program in ["olo-pool", "olo-portal"] {
            std::fs::write(root.join(program), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(root.join(program), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        }
        let mut child = std::process::Command::new(root.join("olo-session"));
        child
            .current_dir(root)
            .env_clear()
            .envs([("HOME", root), ("XDG_RUNTIME_DIR", root), ("TMPDIR", root)])
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", root.join("bus").display()))
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=absent")
            .env("OLO_REALTIME", "0")
            .env("OLO_NO_WAYLAND_PROXY", "1")
            .env(CHILD, std::process::id().to_string())
            .args(["--exact", TEST, "--nocapture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::children_tests::passed(crate::spawn_just_copied(&mut child)).unwrap();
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
        let env = |_: &str, root: &Path| vec![("HOME", root.join("home").into_os_string()), ("XDG_CONFIG_HOME", "config".into()), ("XDG_DATA_HOME", "".into())];
        crate::children_tests::in_children(&["relative config, empty data"], env, |_, root| {
            let home = root.join("home");
            assert_eq!(homes(), Some((home.join(".config"), home.join(".local/share"))));
        });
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
