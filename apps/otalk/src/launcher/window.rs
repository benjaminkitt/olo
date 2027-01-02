//! The name and icon of an OTalk window. app_server, Deskbar and the
//! desktop's other programs know a window by its ID, which is a hash here,
//! and an app opened from O ▸ OTalk Apps has no launcher. So each ID has a
//! desktop entry in Olo's cache. No menu shows it and it has no command. A
//! launcher for the same app is found before it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use olo_sync::Mutex;
use olo_xdg::desktop_entry::{LARGEST, otalk_windows_dir};
use otalk_package::{Draft, Package};

use super::{launcher_icon, path, previous, signed};
use crate::profile::{self, Profile};

/// The folder an entry belongs to. It is the app's in its profile, or the
/// one made for a comparison.
const FOLDER: &str = "X-Olo-Otalk-Folder=";

/// The icon the person chose in the app's preferences. A launcher that is
/// made later takes it from here.
const CHOSEN: &str = "X-Olo-Otalk-Chosen-Icon=";

const ICON: &str = "Icon=";

/// What an app's windows are drawn with. A manifest gives only a name, so
/// it can't point the desktop at a file outside the app's package.
#[derive(Clone)]
pub enum Icon {
    /// One of Olo's, named in the app's manifest.
    Named(String),
    /// One of Olo's, chosen in the app's preferences.
    Chosen(String),
    /// A copy that `new` made of a picture in the app's package.
    Copied(PathBuf),
}

impl Icon {
    /// The icon in the manifest of `package`, for the windows whose ID is
    /// `key`.
    pub fn of(key: &str, package: &Package) -> Result<Self> {
        let name = &package.manifest.icon;
        Self::new(key, name, package.files.get(name).map(Vec::as_slice))
    }

    /// The icon called `name`. If that is a file in the app's package,
    /// `picture` is what the file holds.
    pub fn new(key: &str, name: &str, picture: Option<&[u8]>) -> Result<Self> {
        let drawable = picture.filter(|picture| picture.len() <= olo_xdg::ICON_LIMIT).and_then(|picture| Some((picture, kind(picture)?)));
        let Some((picture, kind)) = drawable else { return Ok(Self::Named(name.to_owned())) };
        // A program keeps what it drew from a file, so a changed picture
        // needs another file.
        let digest = blake3::hash(picture).to_hex();
        let file = otalk_windows_dir().join(format!("{key}-window-{}.{kind}", &digest[..16]));
        // (It can be empty if the computer stopped while it was saved.)
        if !fs::metadata(&file).is_ok_and(|kept| kept.len() == picture.len() as u64) {
            olo_kit::store::write_private(&file, picture)?;
        }
        Ok(Self::Copied(file))
    }

    /// What `Icon=` says. Olo's drawings can be beside `program`.
    pub(super) fn value(&self, program: &Path) -> String {
        match self {
            Self::Named(name) | Self::Chosen(name) => launcher_icon(program, name),
            Self::Copied(file) => file.to_str().filter(|path| !path.contains(char::is_control)).unwrap_or("application").to_owned(),
        }
    }
}

/// The kind of picture, if the desktop can draw it as an icon.
fn kind(picture: &[u8]) -> Option<&'static str> {
    if picture.starts_with(b"\x89PNG") {
        Some("png")
    } else if picture.windows(4).take(512).any(|text| text == b"<svg") {
        Some("svg")
    } else {
        None
    }
}

/// A file called `KEY.desktop` would be found before a launcher that the
/// person keeps under another name.
fn entry_file(key: &str) -> PathBuf {
    otalk_windows_dir().join(format!("{key}-window.desktop"))
}

fn read(entry: &Path) -> Option<String> {
    String::from_utf8(profile::read(entry, LARGEST).ok()?).ok()
}

fn field<'a>(entry: &'a str, name: &str) -> Option<&'a str> {
    entry.lines().find_map(|line| line.strip_prefix(name))
}

/// The picture that an entry has in this folder.
fn copied(entry: &str) -> Option<PathBuf> {
    let file = PathBuf::from(field(entry, ICON)?);
    let here = file.parent() == Some(otalk_windows_dir().as_path());
    here.then_some(file)
}

/// Keeps an entry for the windows whose ID is `key`. An entry that already
/// says this isn't written again, because each write makes the programs
/// that follow this folder read every app's entry.
pub fn show(key: &str, folder: &Path, name: &str, icon: &Icon) -> Result<()> {
    let name = one_line(name);
    let drawn = icon.value(&std::env::current_exe()?);
    let chosen = if let Icon::Chosen(icon) = icon { format!("{CHOSEN}{icon}\n") } else { String::new() };
    let folder = olo_kit::files::file_uri(folder);
    let text = format!("[Desktop Entry]\nType=Application\nName={name}\n{ICON}{drawn}\nNoDisplay=true\nStartupWMClass={key}\nX-Olo-Otalk={key}\n{chosen}{FOLDER}{folder}\n");
    let file = entry_file(key);
    let old = read(&file).unwrap_or_default();
    if old == text {
        return Ok(());
    }
    olo_kit::store::write_private(&file, text.as_bytes())?;
    if let Some(picture) = copied(&old).filter(|picture| copied(&text).as_ref() != Some(picture)) {
        let _ = fs::remove_file(picture);
    }
    // Deleting a profile's folder removes its apps, but not their entries.
    remove(|folder| matches!(folder.try_exists(), Ok(false)));
    Ok(())
}

/// The icon for a launcher that is made now. One chosen in the app's
/// preferences is in the entry of its windows. A picture of the app's own
/// goes when that entry does, so the entry is saved with it even if the
/// app was never opened. One that has the picture already is left alone,
/// since it can have the title of an open window.
pub(super) fn for_launcher(key: &str, folder: &Path, package: &Package) -> Result<Icon> {
    let entry = read(&entry_file(key)).unwrap_or_default();
    if let Some(icon) = field(&entry, CHOSEN) {
        return Ok(Icon::Chosen(icon.to_owned()));
    }
    let icon = Icon::of(key, package)?;
    if let Icon::Copied(picture) = &icon
        && copied(&entry).as_ref() != Some(picture)
    {
        show(key, folder, &package.manifest.name, &icon)?;
    }
    Ok(icon)
}

/// Removes the entries of an app that was removed or a comparison that
/// was closed.
pub fn forget(folder: &Path) {
    remove(|owner| owner == folder);
}

fn remove(gone: impl Fn(&Path) -> bool) {
    let Ok(files) = fs::read_dir(otalk_windows_dir()) else { return };
    for file in files.flatten().map(|file| file.path()).filter(|file| file.extension().is_some_and(|kind| kind == "desktop")) {
        let Some(text) = read(&file) else { continue };
        if field(&text, FOLDER).and_then(olo_xdg::open::file_uri_path).is_some_and(|folder| gone(&folder)) {
            let _ = fs::remove_file(file);
            if let Some(picture) = copied(&text) {
                let _ = fs::remove_file(picture);
            }
        }
    }
}

/// The app's author chose the name, and a value in an entry is one line.
fn one_line(name: &str) -> String {
    name.replace(char::is_control, " ")
}

/// A launcher follows its app's name and icon while it is still as
/// `register` wrote it. One that someone edited stays as it is.
fn refresh(p: &Profile, id: &str, key: &str, name: &str, icon: &Icon) -> Result<()> {
    let path = path(key)?;
    if !path.try_exists()? {
        return Ok(());
    }
    let guard = p.lock(&format!("launcher-{id}"))?;
    // Another process is writing the launcher or removing it.
    if guard.try_lock().is_err() {
        return Ok(());
    }
    let Ok(Some(old)) = previous(&path, key) else { return Ok(()) };
    let body = old.rsplit_once("X-Olo-Otalk-Digest=").map_or("", |(body, _)| body);
    // The drawings beside the program it starts, which can be another
    // installation's.
    let program = body.lines().find_map(|line| line.strip_prefix("Exec=\"")?.split_once('"')).map_or("", |(program, _)| program);
    let icon = icon.value(Path::new(program));
    let body: String = body
        .split_inclusive('\n')
        .map(|line| match line.split_once('=') {
            Some(("Name", _)) => format!("Name={}\n", one_line(name)),
            Some(("Icon", _)) => format!("Icon={icon}\n"),
            _ => line.to_owned(),
        })
        .collect();
    let text = signed(&body);
    if text != old {
        olo_kit::store::write_private(&path, text.as_bytes())?;
        fs::File::open(path.parent().context("The launcher has no folder.")?)?.sync_all()?;
    }
    Ok(())
}

/// The entry of an app with open windows, and its launcher if it has one.
/// They follow edits made to the app in place. Rex's follow the icon
/// chosen in its preferences too.
pub struct Entry {
    profile: Profile,
    app: String,
    key: String,
    /// The app is open as its launcher opens it, neither safe nor private.
    regular: bool,
    look: Mutex<Look>,
    /// Held for each write, so the last one written has the newest look.
    writing: Mutex<()>,
}

#[derive(Clone)]
struct Look {
    revision: Option<String>,
    /// The name in the app's manifest, which its launcher has.
    name: String,
    /// The title its windows open with, which can be in the person's
    /// language.
    title: String,
    icon: Icon,
    chosen: Option<&'static str>,
}

impl Entry {
    pub fn new(profile: &Profile, app: &str, safe: bool, private: bool, draft: &Draft, title: String) -> Arc<Self> {
        let manifest = &draft.base.manifest;
        Arc::new(Self {
            profile: profile.clone(),
            app: app.to_owned(),
            key: super::instance(profile, app, safe, private),
            regular: !safe && !private,
            look: Mutex::new(Look { revision: draft.expected.clone(), name: manifest.name.clone(), title, icon: Icon::Named(manifest.icon.clone()), chosen: None }),
            writing: Mutex::new(()),
        })
    }

    /// Saves the entry of an app that is about to open from `package`.
    pub fn save(&self, package: &Package) {
        let _writing = self.writing.lock().unwrap();
        self.report(Icon::of(&self.key, package).and_then(|icon| {
            self.look.lock().unwrap().icon = icon;
            self.write()
        }));
    }

    /// Follows an edit made to the app in place, once a window shows it.
    pub fn follow(&self, revision: &str) {
        let _writing = self.writing.lock().unwrap();
        self.report(self.take(revision).and_then(|changed| if changed { self.write() } else { Ok(()) }));
    }

    /// Follows the icon the person chose for Rex. Rex can call this on its
    /// UI thread, so a worker writes the files.
    pub fn choose(self: &Arc<Self>, icon: &'static str) {
        let before = self.look.lock().unwrap().chosen.replace(icon);
        if before != Some(icon) {
            let entry = Arc::clone(self);
            olo_kit::app_kit::pool::run(move || {
                let _writing = entry.writing.lock().unwrap();
                entry.report(entry.write());
            })
            .detach();
        }
    }

    /// Takes the name and icon of `revision` if they aren't here yet. A
    /// window can report one that the app has left again.
    fn take(&self, revision: &str) -> Result<bool> {
        if self.look.lock().unwrap().revision.as_deref() == Some(revision) {
            return Ok(false);
        }
        let registry = self.profile.registry();
        if registry.status(&self.app)?.revision != revision {
            return Ok(false);
        }
        let package = registry.revision(&self.app, revision)?.base;
        let icon = Icon::of(&self.key, &package)?;
        let name = package.manifest.name;
        let mut look = self.look.lock().unwrap();
        look.revision = Some(revision.to_owned());
        look.icon = icon;
        // An edit that leaves the name alone leaves the title in the
        // person's language.
        if look.name != name {
            look.title.clone_from(&name);
            look.name = name;
        }
        Ok(true)
    }

    fn write(&self) -> Result<()> {
        let look = self.look.lock().unwrap().clone();
        let icon = look.chosen.map_or(look.icon, |icon| Icon::Chosen(icon.to_owned()));
        // The launcher goes first. The entry then removes a picture that
        // neither has any longer.
        let launcher = if self.regular { refresh(&self.profile, &self.app, &self.key, &look.name, &icon) } else { Ok(()) };
        show(&self.key, &self.profile.root.join(&self.app), &look.title, &icon).and(launcher)
    }

    /// The app opens and runs on without its name and icon.
    fn report(&self, done: Result<()>) {
        if let Err(error) = done {
            eprintln!("Could not give the desktop the name and icon of {}. {error}", self.app);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{broker, launcher::register};
    use olo_xdg::desktop_entry::find;

    /// Runs the test in a process where `home` is the home folder and OTalk
    /// is on. False in the process that only waits for it.
    fn at_home(home: &Path) -> bool {
        let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("HOME", home).env_remove("XDG_DATA_HOME").env_remove("XDG_CACHE_HOME");
        });
        if ran.is_some() {
            return false;
        }
        olo_xdg::experimental::set_otalk_enabled(true);
        true
    }

    /// The app gets another name and icon while its window is open. The
    /// desktop finds both by the window's ID, with a launcher and without
    /// one. The launcher still starts what it did, and one that someone
    /// edited, or that has no mark of ours, isn't written again.
    #[test]
    fn a_window_and_its_launcher_follow_an_edit_made_in_place() -> Result<()> {
        let home = tempfile::tempdir()?;
        if !at_home(home.path()) {
            return Ok(());
        }
        let profile = Profile::new(Some(&home.path().join("profile")))?;
        let registry = profile.registry();
        let first = registry.propose(Package::create("counter", "Counter", "local")?)?;
        otalk_tools::activate(&registry, &first, "Install it")?;
        let edit = |name: &str, icon: &str| -> Result<String> {
            let mut draft = registry.edit("counter")?;
            draft.base.manifest.name = name.into();
            draft.base.manifest.icon = icon.into();
            Ok(otalk_tools::activate(&registry, &draft, "Rename it")?.revision)
        };
        let key = crate::launcher::instance(&profile, "counter", false, false);
        let shown = || find(&key).map(|e| (e.name, e.icon.unwrap_or_default(), e.exec));
        let look = |name: &str, icon: &str, exec: &Option<String>| Some((name.to_owned(), icon.to_owned(), exec.clone()));

        // Its window has a title in the person's language. An edit to the
        // icon alone keeps that.
        let draft = broker::load(&profile, "counter", false)?;
        let entry = Entry::new(&profile, "counter", false, false, &draft, "Zähler".into());
        entry.save(&draft.base);
        assert_eq!(shown(), look("Zähler", "otalk-counter", &None));
        entry.follow(&edit("Counter", "clock")?);
        assert_eq!(shown(), look("Zähler", "clock", &None));
        entry.follow(&edit("Tally", "calendar")?);
        assert_eq!(shown(), look("Tally", "calendar", &None));

        register(&profile, "counter", true)?;
        let exec = find(&key).unwrap().exec;
        assert!(exec.is_some());
        entry.follow(&edit("Abacus", "calculator")?);
        assert_eq!(shown(), look("Abacus", "calculator", &exec));
        // Its mark is still right, or it could not be taken away.
        register(&profile, "counter", false)?;
        assert_eq!(shown(), look("Abacus", "calculator", &None));

        let file = path(&key)?;
        for (line, edited) in [("Name=Abacus", "Name=Mine"), ("X-Olo-Otalk-Digest=", "X-Other=")] {
            register(&profile, "counter", true)?;
            let text = fs::read_to_string(&file)?.replace(line, edited);
            fs::write(&file, &text)?;
            entry.follow(&edit("Sums", "database")?);
            assert_eq!(fs::read_to_string(&file)?, text);
            fs::remove_file(&file)?;
            entry.follow(&edit("Abacus", "calculator")?);
        }

        // An icon chosen in the app's preferences, as Rex's is, comes
        // before the app's own. A launcher made now has it too, and both
        // keep it through the next edit.
        entry.choose("otalk-rex-spook");
        let deadline = Instant::now() + Duration::from_secs(20);
        while shown() != look("Abacus", "otalk-rex-spook", &None) {
            assert!(Instant::now() < deadline, "the chosen icon was never saved: {:?}", shown());
            std::thread::sleep(Duration::from_millis(5));
        }
        register(&profile, "counter", true)?;
        assert_eq!(shown(), look("Abacus", "otalk-rex-spook", &exec));
        entry.follow(&edit("Tally", "calendar")?);
        assert_eq!(shown(), look("Tally", "otalk-rex-spook", &exec));
        Ok(())
    }

    /// An app's icon can be a picture in its own package. The desktop draws
    /// it for a window, with a launcher and without one. It follows an edit,
    /// and no copy is left when the app is gone.
    #[test]
    fn a_picture_in_the_apps_own_package_is_its_icon() -> Result<()> {
        let home = tempfile::tempdir()?;
        if !at_home(home.path()) {
            return Ok(());
        }
        let profile = Profile::new(Some(&home.path().join("profile")))?;
        let registry = profile.registry();
        let with_icon = |mut app: Package, file: &str, picture: Vec<u8>| {
            app.files.retain(|name, _| !name.starts_with("assets/"));
            app.files.insert(file.into(), picture);
            app.manifest.assets = vec![file.into()];
            app.manifest.icon = file.into();
            app
        };
        let red = olo_xdg::Image { width: 64, height: 64, rgba: [255, 0, 0, 255].repeat(64 * 64), premultiplied: false }.to_png().unwrap();
        let blue = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" fill="#00f"/></svg>"##.to_vec();
        let first = registry.propose(with_icon(Package::create("counter", "Counter", "local")?, "assets/icon.png", red))?;
        otalk_tools::activate(&registry, &first, "Install it")?;
        let key = crate::launcher::instance(&profile, "counter", false, false);
        let drawn = || -> Option<[u8; 4]> { olo_xdg::load_icon(&find(&key)?.icon?, 32)?.rgba.first_chunk().copied() };

        // (The app can have a launcher before it is ever opened.)
        register(&profile, "counter", true)?;
        assert_eq!(drawn(), Some([255, 0, 0, 255]), "by its launcher");
        register(&profile, "counter", false)?;
        let draft = broker::load(&profile, "counter", false)?;
        let entry = Entry::new(&profile, "counter", false, false, &draft, "Counter".into());
        entry.save(&draft.base);
        assert_eq!(drawn(), Some([255, 0, 0, 255]), "by its window alone");

        register(&profile, "counter", true)?;
        let mut edited = registry.edit("counter")?;
        edited.base = with_icon(edited.base, "assets/icon.svg", blue);
        entry.follow(&otalk_tools::activate(&registry, &edited, "Draw it again")?.revision);
        assert_eq!(drawn(), Some([0, 0, 255, 255]), "by its launcher after the edit");
        register(&profile, "counter", false)?;
        assert_eq!(drawn(), Some([0, 0, 255, 255]), "by its window after the edit");

        forget(&profile.root.join("counter"));
        assert_eq!(fs::read_dir(otalk_windows_dir())?.count(), 0);
        Ok(())
    }
}
