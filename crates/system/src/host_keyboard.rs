//! The keyboard layout the computer is set to, outside Olo: what a first
//! start of the desktop takes instead of a US keyboard, and what the
//! login screen always has.
//!
//! The person's own choice in GNOME (its dconf database), then in KDE
//! Plasma (`kxkbrc`), then what the administrator gave everyone (dconf's
//! system databases), then the system's: systemd's `vconsole.conf`, X11's
//! `00-keyboard.conf` (localed writes both), Debian's `default/keyboard`,
//! and last the console's keymap, all that an Arch set up by hand has. The
//! login screen has no person yet and reads only the system's.
//!
//! Every file is read as it is, of a bounded size. One that is damaged, or
//! isn't a plain file, counts as not there.

use std::path::{Path, PathBuf};

use olo_xdg::{gvdb, reference};

/// The most of a dconf database that is read. (One with years of GNOME in
/// it is a few hundred kilobytes.)
const DATABASE: u64 = 8 << 20;
/// The most of a settings file that is read.
const TEXT: u64 = 256 << 10;

/// GNOME's keyboard settings in dconf.
const GNOME: &str = "/org/gnome/desktop/input-sources/";

/// Console keymaps systemd's table hasn't got, and the layout and variant
/// of each. (`dvorak` itself is in it. The table names no layout for
/// these, so localed can't either.)
const CONSOLE: [(&str, &str, &str); 5] =
    [("dvorak-uk", "gb", "dvorak"), ("dvorak-ukp", "gb", "dvorakukp"), ("dvorak-programmer", "us", "dvp"), ("dvorak-l", "us", "dvorak-l"), ("dvorak-r", "us", "dvorak-r")];

/// A layout as xkb names it ("us", "dvorak").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    pub layout: String,
    pub variant: String,
    /// Read from a console keymap's own name, which may be no layout of
    /// xkb's: passed over then, where another would be a fault to tell of.
    pub guess: bool,
}

/// Where the settings are read from.
#[derive(Debug, Clone)]
pub struct Places {
    root: PathBuf,
    /// The person's config folder (None: the login screen's, where
    /// nobody has signed in).
    config: Option<PathBuf>,
}

impl Places {
    /// The computer's files and the signed-in person's.
    pub fn person() -> Places {
        Places { root: "/".into(), config: olo_xdg::user_config_home() }
    }

    /// The computer's files alone.
    pub fn computer() -> Places {
        Places { root: "/".into(), config: None }
    }

    /// A test's tree: `root/etc`, `root/usr`, and the person's config
    /// folder at `root/config`.
    pub fn under(root: &Path, person: bool) -> Places {
        Places { root: root.to_owned(), config: person.then(|| root.join("config")) }
    }

    fn text(&self, path: &str) -> Option<String> {
        reference::read_text(&self.root.join(path), TEXT)
    }
}

/// The layouts the computer is set to, as each place that names any has
/// them: the place that counts first, and in each the one to use first.
pub fn sources(places: &Places) -> Vec<Vec<Layout>> {
    let mut found = Vec::new();
    if let Some(config) = &places.config {
        found.push(gnome(&config.join("dconf/user")));
        found.push(reference::read_text(&config.join("kxkbrc"), TEXT).map(|t| plasma(&t)).unwrap_or_default());
        for name in databases(&places.text("etc/dconf/profile/user").unwrap_or_default()) {
            found.push(gnome(&places.root.join("etc/dconf/db").join(name)));
        }
    }
    let console = places.text("etc/vconsole.conf").unwrap_or_default();
    found.push(variables(&console));
    found.push(places.text("etc/X11/xorg.conf.d/00-keyboard.conf").map(|t| xorg(&t)).unwrap_or_default());
    found.push(places.text("etc/default/keyboard").map(|t| variables(&t)).unwrap_or_default());
    if let Some(keymap) = variable(&console, "KEYMAP") {
        found.push(keymap_layouts(&keymap, &places.text("usr/share/systemd/kbd-model-map").unwrap_or_default()));
    }
    found.retain(|layouts| !layouts.is_empty());
    found
}

/// xkb's comma-separated lists as layouts, each with its variant. A list
/// with a name xkb couldn't have is left out whole.
fn listed(layouts: &str, variants: &str) -> Vec<Layout> {
    let sane = |s: &str| s.len() < 1024 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.,:+".contains(&b));
    if !sane(layouts) || !sane(variants) {
        return Vec::new();
    }
    let mut variants = variants.split(',');
    let mut found: Vec<Layout> = Vec::new();
    for layout in layouts.split(',') {
        let next = Layout { layout: layout.into(), variant: variants.next().unwrap_or_default().into(), guess: false };
        if !layout.is_empty() && !found.contains(&next) {
            found.push(next);
        }
    }
    found
}

/// GNOME's layouts in the dconf database at `path`: the one last used
/// first, then the rest in Settings' order.
fn gnome(path: &Path) -> Vec<Layout> {
    let Some(db) = reference::read_bytes(path, DATABASE).and_then(|b| gvdb::read(&b).ok()) else { return Vec::new() };
    let pairs = |key: &str| -> Vec<(String, String)> {
        let sources = db.get(&format!("{GNOME}{key}")).and_then(|v| variant(v, "a(ss)")).and_then(array).unwrap_or_default();
        sources.into_iter().filter_map(pair).collect()
    };
    let sources = pairs("sources");
    let mut order: Vec<(String, String)> = pairs("mru-sources").into_iter().filter(|s| sources.contains(s)).collect();
    order.extend(sources);
    let mut found: Vec<Layout> = Vec::new();
    // (An input method's engine, `ibus`, isn't a layout.)
    for (_, id) in order.iter().filter(|(kind, _)| kind == "xkb") {
        let (layout, variant) = id.split_once('+').unwrap_or((id, ""));
        found.extend(listed(layout, variant).into_iter().filter(|l| !found.contains(l)).collect::<Vec<_>>());
    }
    found
}

/// The system databases a dconf profile names, in its order.
fn databases(profile: &str) -> Vec<&str> {
    profile.lines().filter_map(|l| l.split('#').next()?.trim().strip_prefix("system-db:")).filter(|name| !name.is_empty() && !name.contains(['/', '\0'])).collect()
}

/// The data of `value`, a serialized GVariant "v", if it is of `kind`.
fn variant<'a>(value: &'a [u8], kind: &str) -> Option<&'a [u8]> {
    value.strip_suffix(kind.as_bytes())?.strip_suffix(&[0])
}

/// The bytes of a GVariant framing offset in a container of `size`.
fn offset_size(size: usize) -> usize {
    match size {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn offset(bytes: &[u8]) -> usize {
    bytes.iter().rev().fold(0, |n, b| n << 8 | usize::from(*b))
}

/// The elements of a GVariant array of strings, or of tuples of them: each
/// one's end is in a table after them, whose own start is the last end.
fn array(data: &[u8]) -> Option<Vec<&[u8]>> {
    if data.is_empty() {
        return Some(Vec::new());
    }
    let size = offset_size(data.len());
    let table = offset(data.get(data.len().checked_sub(size)?..)?);
    let ends = data.get(table..)?;
    if ends.len() % size != 0 {
        return None;
    }
    let mut start = 0;
    ends.chunks(size)
        .map(|end| {
            let end = offset(end);
            let element = data.get(start..end).filter(|_| end <= table);
            start = end;
            element
        })
        .collect()
}

/// A GVariant string: UTF-8, ended by a zero.
fn string(data: &[u8]) -> Option<String> {
    String::from_utf8(data.strip_suffix(&[0])?.to_vec()).ok()
}

/// A GVariant tuple of two strings: the first one's end is after them.
fn pair(data: &[u8]) -> Option<(String, String)> {
    let (strings, first) = data.split_at_checked(data.len().checked_sub(offset_size(data.len()))?)?;
    let (a, b) = strings.split_at_checked(offset(first))?;
    Some((string(a)?, string(b)?))
}

/// Plasma's layouts, when its settings are used at all (`Use`: else Plasma
/// takes the system's).
fn plasma(text: &str) -> Vec<Layout> {
    let section = text.lines().map(str::trim).skip_while(|l| *l != "[Layout]").skip(1).take_while(|l| !l.starts_with('['));
    let settings: Vec<(&str, &str)> = section.filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim(), v.trim())).collect();
    let get = |key: &str| settings.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| *v);
    if !get("Use").eq_ignore_ascii_case("true") {
        return Vec::new();
    }
    listed(get("LayoutList"), get("VariantList"))
}

/// `name`'s value in a file of shell assignments, unquoted. The last one
/// counts.
fn variable(text: &str, name: &str) -> Option<String> {
    let value = text.lines().rev().find_map(|l| l.trim().strip_prefix(name)?.strip_prefix('='))?.trim();
    let quoted = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.split(*q).next());
    // (A comment may follow a value.)
    let value = quoted.unwrap_or_else(|| value.split_whitespace().next().unwrap_or_default());
    (!value.is_empty()).then(|| value.to_owned())
}

fn variables(text: &str) -> Vec<Layout> {
    let get = |name| variable(text, name).unwrap_or_default();
    listed(&get("XKBLAYOUT"), &get("XKBVARIANT"))
}

/// The layouts in an X11 keyboard section (`Option "XkbLayout" "us"`).
fn xorg(text: &str) -> Vec<Layout> {
    let get = |name: &str| {
        let value = text.lines().filter(|l| l.trim_start().get(..6).is_some_and(|w| w.eq_ignore_ascii_case("option"))).find_map(|l| {
            let mut quoted = l.split('"').skip(1).step_by(2);
            quoted.next()?.eq_ignore_ascii_case(name).then(|| quoted.next()).flatten()
        });
        value.unwrap_or_default()
    };
    listed(get("XkbLayout"), get("XkbVariant"))
}

/// The layouts of a console keymap: by systemd's `table` (console keymap,
/// layout, model, variant, options), else by its own name.
fn keymap_layouts(keymap: &str, table: &str) -> Vec<Layout> {
    // (A keymap may be named by its file.)
    let name = keymap.rsplit('/').next().unwrap_or(keymap);
    let name = name.split(".map").next().unwrap_or(name);
    let rows = table.lines().filter(|l| !l.trim_start().starts_with('#')).map(|l| l.split_whitespace().collect::<Vec<_>>());
    let given = |s: &str| if s == "-" { String::new() } else { s.to_owned() };
    if let Some(row) = rows.into_iter().find(|r| r.len() >= 4 && r[0] == name) {
        return listed(&given(row[1]), &given(row[3]));
    }
    if let Some((_, layout, variant)) = CONSOLE.iter().find(|(n, ..)| *n == name) {
        return listed(layout, variant);
    }
    // (localectl lists keymaps made from every layout, named LAYOUT or
    // LAYOUT-VARIANT.)
    let (layout, variant) = name.split_once('-').unwrap_or((name, ""));
    listed(layout, variant).into_iter().map(|l| Layout { guess: true, ..l }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, path: &str, bytes: impl AsRef<[u8]>) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    // zvariant 5's GVariant is deprecated for a crate of its own in 6 (as
    // in `dconf`).
    #[allow(deprecated)]
    fn gvariant(value: zvariant::Value<'_>) -> Vec<u8> {
        zvariant::to_bytes(zvariant::serialized::Context::new_gvariant(zvariant::LE, 0), &value).unwrap().bytes().to_vec()
    }

    /// GNOME's database with these sources, and the ones last used first.
    fn database(sources: &[(&str, &str)], recent: &[(&str, &str)]) -> Vec<u8> {
        let mut db = gvdb::Db::new();
        db.insert(format!("{GNOME}sources"), gvariant(sources.to_vec().into()));
        db.insert(format!("{GNOME}mru-sources"), gvariant(recent.to_vec().into()));
        db.insert("/org/gnome/desktop/interface/color-scheme".into(), gvariant("prefer-dark".into()));
        gvdb::write(&db)
    }

    fn named(places: &Places) -> Vec<Vec<(String, String)>> {
        sources(places).into_iter().map(|layouts| layouts.into_iter().map(|l| (l.layout, l.variant)).collect()).collect()
    }

    fn owned(layouts: &[(&str, &str)]) -> Vec<(String, String)> {
        layouts.iter().map(|(l, v)| (l.to_string(), v.to_string())).collect()
    }

    /// The person's GNOME, then Plasma, then the administrator's, then each
    /// of the system's: each is what the next start has once those before
    /// it are gone.
    #[test]
    fn the_persons_choice_comes_before_the_systems() {
        let dir = crate::test_dir::new("host-keyboard-");
        let root = dir.path();
        put(root, "config/dconf/user", database(&[("xkb", "de"), ("ibus", "anthy"), ("xkb", "us+dvorak")], &[("xkb", "gone"), ("ibus", "anthy"), ("xkb", "us+dvorak"), ("xkb", "de")]));
        put(root, "config/kxkbrc", "[Layout]\nDisplayNames=,\nLayoutList=gb,us\nOptions=compose:ralt\nUse=true\nVariantList=dvorak,\n\n[$Version]\nLayoutList=xx\n");
        put(root, "etc/dconf/profile/user", "user-db:user\nsystem-db:local # ours\nsystem-db:../../secret\n");
        put(root, "etc/dconf/db/local", database(&[("xkb", "fr+bepo")], &[]));
        put(root, "etc/vconsole.conf", "# localed's\nKEYMAP=dvorak\nXKBLAYOUT=\"se,ru\"\nXKBVARIANT=dvorak,\nXKBOPTIONS=terminate:ctrl_alt_bksp,grp:shifts_toggle\n");
        put(
            root,
            "etc/X11/xorg.conf.d/00-keyboard.conf",
            "Section \"InputClass\"\n  Identifier \"system-keyboard\"\n  Option \"XkbModel\" \"pc105\"\n  Option \"xkblayout\" \"no\"\n  Option \"XkbVariant\" \"dvorak\"\nEndSection\n",
        );
        put(root, "etc/default/keyboard", "XKBMODEL=pc105\nXKBLAYOUT='dk'\nXKBVARIANT=\"\"\n");
        put(root, "usr/share/systemd/kbd-model-map", "# console xlayout\ndvorak us pc105 dvorak terminate:ctrl_alt_bksp\ndvorak us pc105 dvorak-alt-intl -\n");

        let own = [owned(&[("us", "dvorak"), ("de", "")]), owned(&[("gb", "dvorak"), ("us", "")]), owned(&[("fr", "bepo")])];
        let system = [owned(&[("se", "dvorak"), ("ru", "")]), owned(&[("no", "dvorak")]), owned(&[("dk", "")]), owned(&[("us", "dvorak")])];
        assert_eq!(named(&Places::under(root, true)), [own.to_vec(), system.to_vec()].concat(), "the one in use first of GNOME's");
        assert_eq!(named(&Places::under(root, false)), system, "the login screen has the system's alone");

        // Plasma with its own settings off uses the system's.
        put(root, "config/kxkbrc", "[Layout]\nLayoutList=gb\nUse=false\n");
        assert!(!named(&Places::under(root, true)).contains(&owned(&[("gb", "")])));
    }

    /// An Arch set up by hand has the keymap alone.
    #[test]
    fn a_console_keymap_alone_names_the_layout() {
        let table = "ru ru,us pc105 - terminate:ctrl_alt_bksp,grp:shifts_toggle\nuk gb pc105 - -\nde-latin1 de pc105 - -\n";
        for (keymap, layouts) in [
            ("ru", vec![("ru", ""), ("us", "")]),
            ("uk", vec![("gb", "")]),
            ("de-latin1", vec![("de", "")]),
            ("dvorak-uk", vec![("gb", "dvorak")]),
            ("dvorak-programmer", vec![("us", "dvp")]),
            ("/usr/share/kbd/keymaps/i386/dvorak/dvorak-l.map.gz", vec![("us", "dvorak-l")]),
            ("gb-dvorak", vec![("gb", "dvorak")]),
            ("ch-de_nodeadkeys", vec![("ch", "de_nodeadkeys")]),
        ] {
            let dir = crate::test_dir::new("host-keymap-");
            put(dir.path(), "etc/vconsole.conf", format!("KEYMAP={keymap}\n"));
            put(dir.path(), "usr/share/systemd/kbd-model-map", table);
            assert_eq!(named(&Places::under(dir.path(), true)), [owned(&layouts)], "{keymap}");
        }
    }

    /// A damaged, huge or strange file must not stop the desktop starting
    /// or be waited for: the next one is read.
    #[test]
    fn what_cannot_be_read_is_passed_over() {
        let dir = crate::test_dir::new("host-damaged-");
        let root = dir.path();
        put(root, "etc/vconsole.conf", "XKBLAYOUT=gb\n");
        let good = database(&[("xkb", "us+dvorak")], &[("xkb", "us+dvorak")]);
        let person = Places::under(root, true);
        let (all, system) = (|| named(&person), owned(&[("gb", "")]));
        // Cut short, and with any one byte wrong.
        for cut in 0..good.len() {
            put(root, "config/dconf/user", &good[..cut]);
            assert_eq!(all().last(), Some(&system));
        }
        for at in 0..good.len() {
            for wrong in [0, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = wrong;
                put(root, "config/dconf/user", &bad);
                assert_eq!(all().last(), Some(&system));
            }
        }
        put(root, "config/dconf/user", "");
        // Names xkb can't have, one with the zero that ends a C string.
        put(root, "config/kxkbrc", "[Layout]\nUse=true\nLayoutList=u\0s,../../x\n");
        assert_eq!(all(), std::slice::from_ref(&system));
        // A FIFO nobody writes to, and more than anyone's settings.
        std::fs::remove_file(root.join("config/kxkbrc")).unwrap();
        let fifo = std::ffi::CString::new(root.join("config/kxkbrc").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a path ended by a zero.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::fs::File::create(root.join("config/dconf/user")).unwrap().set_len(DATABASE + 1).unwrap();
        assert_eq!(all(), std::slice::from_ref(&system));
    }
}
