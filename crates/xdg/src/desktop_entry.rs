//! Freedesktop `.desktop` entries: the installed applications Deskbar
//! lists and launches, and how Wayland app ids map back to names/icons.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use crate::experimental;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesktopEntry {
    /// File stem, e.g. `org.gnome.Nautilus`.
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub exec: Option<String>,
    pub icon: Option<String>,
    pub categories: Vec<String>,
    pub terminal: bool,
    pub no_display: bool,
    pub startup_wm_class: Option<String>,
    /// The X-Olo-Otalk marker survives a copy under another name.
    pub otalk_launcher: bool,
    /// MIME types it opens (`MimeType=`).
    pub mime_types: Vec<String>,
    /// A program that must be there for it to run (`TryExec=`).
    pub try_exec: Option<String>,
    /// What else it can start (`[Desktop Action …]`, in `Actions=`'s
    /// order): a web app's pages, a browser's private window.
    pub actions: Vec<EntryAction>,
}

/// One of an entry's actions (`Actions=` names it, `[Desktop Action ID]`
/// says it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EntryAction {
    pub id: String,
    pub name: String,
    pub exec: Option<String>,
}

/// Where applications' desktop entries are, most personal first.
pub fn app_dirs() -> Vec<PathBuf> {
    app_dirs_from(|key| std::env::var_os(key))
}

/// [`app_dirs`] for the environment `var` gives: the person's data folder
/// ([`crate::user_data_home`]), then `XDG_DATA_DIRS`' absolute folders
/// (the spec's two when it's unset or empty).
fn app_dirs_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = crate::xdg_data_dirs_from(var).into_iter().map(|d| d.join("applications")).collect();
    v.push("/var/lib/flatpak/exports/share/applications".into());
    // The entries Olo makes come last, so an installed one wins.
    v.push(appimages_dir());
    v.push(otalk_windows_dir());
    v
}

/// Where the entries made for AppImages are (`olo_appimage`): each
/// `NoDisplay`, naming its AppImage and the icon taken out of it, so a
/// running one is found by its app id as an installed app is.
pub fn appimages_dir() -> PathBuf {
    crate::cache_dir().join("appimages/applications")
}

/// Where OTalk keeps an entry for the windows of each app it opens
/// (`apps/otalk/src/launcher/window.rs`). An app opened from O ▸ OTalk
/// Apps has no launcher, and its window id is a hash, so this is where
/// its name and icon are found. Each is `NoDisplay` and has no command.
/// It is found by `StartupWMClass`, never by its file's name.
pub fn otalk_windows_dir() -> PathBuf {
    crate::cache_dir().join("otalk/applications")
}

/// The entry in the file at `path` (an autostart entry, one dropped on
/// Deskbar), if it is an application's.
pub fn parse_file(path: &Path) -> Option<DesktopEntry> {
    parse(path)
}

/// The largest desktop entry read, in bytes. The largest installed on
/// the computer it was set on is 37 KB (KDE's Spectacle, with its name in
/// every language); Chrome's web apps write about 1 KB.
pub const LARGEST: u64 = 128 * 1024;

/// The most actions an entry offers: those `Actions=` lists first. Chrome
/// gives a web app up to 10, and KDE's Spectacle has 9.
pub const MOST_ACTIONS: usize = 16;

/// The text of the regular file at `path`, of at most `limit` bytes.
/// Nothing else is opened (a FIFO named like one would hold its reader
/// for good, a device can act on being opened), and the file is checked
/// again once it is open. With `follow` false a link at `path` is
/// refused (`ELOOP`), as a file that's to be written again must be.
pub(crate) fn read_regular(path: &Path, follow: bool, limit: u64) -> std::io::Result<(std::fs::File, String)> {
    use std::{io::Read as _, os::unix::fs::OpenOptionsExt as _};
    let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {why}", path.display()));
    let meta = if follow { std::fs::metadata(path)? } else { std::fs::symlink_metadata(path)? };
    if !meta.is_file() {
        return Err(if meta.is_symlink() { std::io::Error::from_raw_os_error(libc::ELOOP) } else { refuse("not a regular file") });
    }
    let no_follow = if follow { 0 } else { libc::O_NOFOLLOW };
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | no_follow).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refuse("not a regular file"));
    }
    if meta.len() > limit {
        return Err(refuse("too large"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(refuse("too large"));
    }
    let text = String::from_utf8(bytes).map_err(|_| refuse("not UTF-8"))?;
    Ok((file, text))
}

pub(crate) fn parse(path: &Path) -> Option<DesktopEntry> {
    parse_with_otalk(path, experimental::otalk_enabled())
}

fn parse_with_otalk(path: &Path, enabled: bool) -> Option<DesktopEntry> {
    let id = path.file_stem()?.to_string_lossy();
    if !enabled && experimental::is_otalk_id(&id) {
        return None;
    }
    let (_, text) = read_regular(path, true, LARGEST).ok()?;
    let lang = std::env::var("LANG").ok().and_then(|l| l.split(['.', '_']).next().map(str::to_owned));
    let mut e = DesktopEntry { id: id.into_owned(), path: path.to_owned(), ..Default::default() };
    // The group a line is in: the entry's own, an action's (its index in
    // `actions`), or another's.
    enum Group {
        Main,
        Action(usize),
        Other,
    }
    let mut group = Group::Other;
    let mut localized_name = None;
    let mut listed: Vec<String> = Vec::new();
    // Each action's group, the first of its id, and where it is in
    // `actions` by its id.
    let mut actions: Vec<(EntryAction, Option<String>)> = Vec::new();
    let mut action_at: HashMap<String, usize> = HashMap::new();
    let mut is_app = false;
    let mut hidden = false;
    let localized = |k: &str| lang.as_ref().is_some_and(|l| k.strip_prefix("Name[").and_then(|r| r.strip_suffix(']')) == Some(l.as_str()));
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = match name.strip_prefix("Desktop Action ") {
                _ if name == "Desktop Entry" => Group::Main,
                Some(id) if action_at.contains_key(id) => Group::Other,
                Some(id) => {
                    action_at.insert(id.to_owned(), actions.len());
                    actions.push((EntryAction { id: id.to_owned(), ..Default::default() }, None));
                    Group::Action(actions.len() - 1)
                }
                None => Group::Other,
            };
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim().to_owned());
        match group {
            Group::Other => {}
            Group::Action(i) => {
                let (a, local) = &mut actions[i];
                match k {
                    "Name" => a.name = v,
                    "Exec" => a.exec = Some(v),
                    _ if localized(k) => *local = Some(v),
                    _ => {}
                }
            }
            Group::Main => match k {
                "Type" => is_app = v == "Application",
                "Name" => e.name = v,
                "GenericName" => e.generic_name = Some(v),
                "Comment" => e.comment = Some(v),
                "Exec" => e.exec = Some(v),
                "TryExec" => e.try_exec = Some(v),
                "Icon" => e.icon = Some(v),
                "Categories" => e.categories = v.split(';').filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                "Terminal" => e.terminal = v == "true",
                "NoDisplay" => e.no_display = v == "true",
                "Hidden" => hidden = v == "true",
                "StartupWMClass" => e.startup_wm_class = Some(v),
                "X-Olo-Otalk" => e.otalk_launcher = experimental::is_otalk_id(&v),
                "MimeType" => e.mime_types = v.split(';').filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                "Actions" => listed = v.split(';').filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                _ if localized(k) => localized_name = Some(v),
                _ => {}
            },
        }
    }
    if !enabled && e.is_otalk() {
        return None;
    }
    if let Some(n) = localized_name {
        e.name = n;
    }
    // Those `Actions=` names, in its order, each once, with a name and a
    // command (one without has nothing to start, and Olo doesn't start
    // programs over D-Bus), and no more than `MOST_ACTIONS`.
    for id in listed {
        if e.actions.len() == MOST_ACTIONS {
            break;
        }
        let Some(&i) = action_at.get(&id) else { continue };
        let Some((mut a, local)) = actions.get_mut(i).map(std::mem::take) else { continue };
        if let Some(n) = local {
            a.name = n;
        }
        if !a.name.is_empty() && a.exec.as_deref().is_some_and(|x| !x.trim().is_empty()) {
            e.actions.push(a);
        }
    }
    // Olo's own icon for a program it has one for (Chrome, Slack), over
    // whatever the program ships.
    if is_app && crate::has_own_icon(&e.id) {
        e.icon = Some(e.id.clone());
    }
    (is_app && !hidden && !e.name.is_empty()).then_some(e)
}

/// [`all`], refreshed when an applications folder or visibility changes.
pub fn all_cached() -> std::sync::Arc<Vec<DesktopEntry>> {
    type Kept = olo_sync::Mutex<Option<(Vec<Option<std::time::SystemTime>>, std::sync::Arc<Vec<DesktopEntry>>)>>;
    static KEPT: std::sync::OnceLock<Kept> = std::sync::OnceLock::new();
    let stamps = stamps();
    let kept = KEPT.get_or_init(Default::default);
    if let Some((s, all)) = kept.lock().unwrap().as_ref()
        && *s == stamps
    {
        return all.clone();
    }
    let fresh = std::sync::Arc::new(all());
    *kept.lock().unwrap() = Some((stamps, fresh.clone()));
    fresh
}

/// Folder modification times and a final stamp for changes in visibility.
/// Enabling OTalk leaves the installed launcher files untouched.
pub fn stamps() -> Vec<Option<std::time::SystemTime>> {
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(experimental::generation());
    app_dirs().iter().map(|d| std::fs::metadata(d).and_then(|m| m.modified()).ok()).chain([Some(stamp)]).collect()
}

pub fn all() -> Vec<DesktopEntry> {
    all_with_otalk(experimental::otalk_enabled())
}

/// Read installed apps for a settings snapshot supplied by the caller.
/// The user's entries take precedence over system entries.
pub fn all_with_otalk(enabled: bool) -> Vec<DesktopEntry> {
    let mut seen: HashMap<String, DesktopEntry> = HashMap::new();
    for dir in app_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for f in rd.flatten() {
            let p = f.path();
            if p.extension().is_some_and(|x| x == "desktop") {
                let id = p.file_stem().unwrap().to_string_lossy().into_owned();
                if seen.contains_key(&id) {
                    continue;
                }
                if let Some(e) = parse_with_otalk(&p, enabled) {
                    seen.insert(id, e);
                }
            }
        }
    }
    // An OTalk app can have a launcher too, saved under any file name. The
    // entries for windows go last so the launcher is the one found.
    let windows = otalk_windows_dir();
    let mut v: Vec<_> = seen.into_values().collect();
    v.sort_by_cached_key(|e| (e.path.starts_with(&windows), e.name.to_lowercase()));
    v
}

/// The entry for a Wayland app id: by file name, then by StartupWMClass,
/// then case-insensitively by the id's last component.
pub fn find(app_id: &str) -> Option<DesktopEntry> {
    if app_id.is_empty() || !experimental::visible(app_id) {
        return None;
    }
    for dir in app_dirs() {
        if let Some(e) = parse(&dir.join(format!("{app_id}.desktop"))) {
            return Some(e);
        }
    }
    find_by_class(&all(), app_id, experimental::otalk_enabled()).cloned()
}

/// As [`find`], among `entries` (from [`all`], kept: reading them all
/// takes milliseconds) rather than on disk.
pub fn find_among<'a>(entries: &'a [DesktopEntry], app_id: &str) -> Option<&'a DesktopEntry> {
    find_among_with_otalk(entries, app_id, experimental::otalk_enabled())
}

/// Search a menu using the same setting it supplied to [`all_with_otalk`].
pub fn find_among_with_otalk<'a>(entries: &'a [DesktopEntry], app_id: &str, enabled: bool) -> Option<&'a DesktopEntry> {
    if app_id.is_empty() || !enabled && experimental::is_otalk_id(app_id) {
        return None;
    }
    entries.iter().find(|e| e.id == app_id && (enabled || !e.is_otalk())).or_else(|| find_by_class(entries, app_id, enabled))
}

/// The entry for `app_id` by StartupWMClass, then case-insensitively by
/// the id's last component.
fn find_by_class<'a>(entries: &'a [DesktopEntry], app_id: &str, enabled: bool) -> Option<&'a DesktopEntry> {
    let lower = app_id.to_lowercase();
    let last = lower.rsplit('.').next().unwrap_or(&lower).to_owned();
    let visible = |e: &DesktopEntry| enabled || !e.is_otalk();
    entries
        .iter()
        .find(|e| e.startup_wm_class.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(app_id)) && visible(e))
        .or_else(|| entries.iter().find(|e| e.id.to_lowercase() == lower && visible(e)))
        .or_else(|| entries.iter().find(|e| e.id.to_lowercase().rsplit('.').next() == Some(last.as_str()) && visible(e)))
}

impl DesktopEntry {
    pub fn is_otalk(&self) -> bool {
        self.otalk_launcher || experimental::is_otalk_id(&self.id) || self.startup_wm_class.as_deref().is_some_and(experimental::is_otalk_id)
    }

    pub(crate) fn visible(&self) -> bool {
        !self.is_otalk() || experimental::otalk_enabled()
    }

    /// Its command line takes files or links (`%f`, `%F`, `%u`, `%U`): it
    /// can open one.
    pub fn takes_files(&self) -> bool {
        self.exec_words().iter().any(|p| matches!(p.trim_matches('\''), "%f" | "%F" | "%u" | "%U"))
    }

    /// The words of its command line (`Exec`), its quotes and escapes
    /// read as the specification says, field codes and all; empty
    /// without one.
    pub fn exec_words(&self) -> Vec<String> {
        self.exec.as_deref().map(crate::open::split_exec).unwrap_or_default()
    }

    /// The expanded command for the palette, without Terminal's wrapper.
    pub fn command(&self) -> Option<String> {
        let argv = crate::open::launch_line(self)?;
        Some(crate::launcher::shown(if self.terminal { &argv[2..] } else { &argv }))
    }

    /// Start the application detached from us, in a scope of its own
    /// (`scope`), unless it runs in Terminal.
    pub fn launch(&self) -> std::io::Result<()> {
        self.start(false)
    }

    /// Start it as a copy of its own, beside one running (Deskbar's
    /// ⌘-click): Olo's apps then don't hand the launch to the copy running
    /// (`NEW_INSTANCE`); another program does as it does (Chrome opens a
    /// window in the one it has).
    pub fn launch_new_instance(&self) -> std::io::Result<()> {
        self.start(true)
    }

    fn start(&self, new_instance: bool) -> std::io::Result<()> {
        let mut argv = crate::open::launch_line(self).ok_or_else(|| std::io::Error::other("no Exec line"))?;
        // A bare program name can also refer to a sibling of the launcher.
        if let Some(name) = argv[0].to_str().filter(|name| !name.contains('/'))
            && let Some(program) = crate::find_program(name)
        {
            argv[0] = program.into_os_string();
        }
        crate::open::check_ours_utf8_argv(&argv)?;
        crate::open::spawn_entry(&argv, self, |_| None, new_instance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apps are looked for in the data folders the XDG variables name: an
    /// absolute `XDG_DATA_HOME` over the home folder's, `XDG_DATA_DIRS`
    /// without its relative entries, and the spec's folders when it's
    /// empty.
    #[test]
    fn apps_are_looked_for_where_the_xdg_variables_say() {
        fn env(data_home: &'static str, data_dirs: &'static str) -> impl Fn(&str) -> Option<std::ffi::OsString> {
            move |key| match key {
                "HOME" => Some("/home/sam".into()),
                "XDG_DATA_HOME" => Some(data_home.into()),
                "XDG_DATA_DIRS" => Some(data_dirs.into()),
                _ => None,
            }
        }
        let apps = |dirs: &[&str]| dirs.iter().map(|d| Path::new(d).join("applications")).collect::<Vec<_>>();
        let found = app_dirs_from(env("/data/sam", "share:/opt/share"));
        assert_eq!(found[..2], apps(&["/data/sam", "/opt/share"]), "{found:?}");
        let found = app_dirs_from(env("relative", ""));
        assert_eq!(found[..3], apps(&["/home/sam/.local/share", "/usr/local/share", "/usr/share"]), "{found:?}");
    }

    /// Olo's own icon wins over the one a program's entry names (Slack's
    /// is a path into its install).
    #[test]
    fn own_icons_win() {
        let dir = crate::test_dir::new("entry-");
        let p = dir.path().join("slack.desktop");
        std::fs::write(&p, "[Desktop Entry]\nType=Application\nName=Slack\nIcon=/opt/slack/slack.png\nStartupWMClass=Slack\n").unwrap();
        assert_eq!(parse(&p).unwrap().icon.as_deref(), Some("slack"));
        let q = dir.path().join("someapp.desktop");
        std::fs::write(&q, "[Desktop Entry]\nType=Application\nName=Some App\nIcon=someapp\n").unwrap();
        assert_eq!(parse(&q).unwrap().icon.as_deref(), Some("someapp"));
    }

    /// An OTalk window's id is a hash, so the entry OTalk keeps for it
    /// says which app it is. It counts only while OTalk is on. A launcher
    /// the person has for the same app is found before it, whatever its
    /// file and the app in it are called.
    #[test]
    fn an_otalk_window_is_named_by_its_launcher_then_by_the_entry_kept_for_it() {
        crate::in_private_config(&["window"], |_, root| {
            const WINDOW: &str = "olo.otalk.0123456789abcdef01234567";
            let save = |folder: &Path, file: &str, name: &str, more: &str| {
                std::fs::create_dir_all(folder).unwrap();
                std::fs::write(folder.join(file), format!("[Desktop Entry]\nType=Application\nName={name}\n{more}\nStartupWMClass={WINDOW}\nX-Olo-Otalk={WINDOW}\n")).unwrap();
            };
            let name = || {
                let found = find(WINDOW);
                assert_eq!(found.as_ref(), find_among(&all(), WINDOW), "one read of every entry finds another");
                found.map(|e| e.name)
            };
            save(&otalk_windows_dir(), &format!("{WINDOW}-window.desktop"), "Hours", "Icon=otalk-hours\nNoDisplay=true");
            assert_eq!(name(), None, "OTalk is off");
            assert!(experimental::set_otalk_enabled(true));
            assert_eq!(name().as_deref(), Some("Hours"));
            save(&root.join("home/.local/share/applications"), "sheet.desktop", "Timesheet", "Exec=otalk open hours %F");
            assert_eq!(name().as_deref(), Some("Timesheet"));
        });
    }

    /// Only a command that takes files can open one.
    #[test]
    fn takes_files() {
        let entry = |exec: &str| DesktopEntry { exec: Some(exec.into()), ..Default::default() };
        assert!(entry("firefox %u").takes_files() && entry("sh -c 'x \"%F\"'").takes_files() && entry("eog \"%U\"").takes_files());
        assert!(!entry("btop").takes_files() && !entry("app --icon %i").takes_files() && !DesktopEntry::default().takes_files());
    }

    #[test]
    fn launching_a_desktop_entry_preserves_the_quoted_arguments() {
        use std::{
            fs,
            os::unix::fs::PermissionsExt as _,
            time::{Duration, Instant},
        };
        crate::in_private_config(&["normal", "new"], |case, _| {
            let app = "olo test program";
            fs::write(app, "#!/bin/sh\nprintf '%s\\n' \"$OLO_NEW_INSTANCE\" \"$@\" > words\nprintf done > finished\n").unwrap();
            fs::set_permissions(app, fs::Permissions::from_mode(0o700)).unwrap();
            let path = Path::new("test.desktop");
            fs::write(path, "[Desktop Entry]\nType=Application\nName=Test\nExec=\"./olo test program\" \"two   spaces\" \"100%%\" \"%f\" \"\" %c\n").unwrap();
            let mut entry = parse_file(path).unwrap();
            // This private command has no desktop scope.
            entry.id.clear();
            if case == "new" {
                entry.launch_new_instance().unwrap();
            } else {
                entry.launch().unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while !Path::new("finished").is_file() {
                assert!(Instant::now() < deadline, "waiting for the desktop entry to run");
                std::thread::sleep(Duration::from_millis(5));
            }
            let flag = if case == "new" { "1" } else { "" };
            assert_eq!(fs::read_to_string("words").unwrap(), format!("{flag}\ntwo   spaces\n100%\n\nTest\n"));
        });
    }
}
