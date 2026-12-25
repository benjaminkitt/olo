//! The keyboard layouts xkb has, and what each is called: its registry
//! (`rules/evdev.xml`, and `evdev.extras.xml` for the rarer ones), with
//! the names xkeyboard-config's translators gave them. And the names of
//! the countries and the languages it says each is for, by which a person
//! looks for one.
//!
//! The folders are the ones libxkbcommon looks for a layout in, so one a
//! person or an administrator added is listed too.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use olo_xdg::reference;
use quick_xml::events::Event;

/// The most of a registry that is read. (evdev.xml is 270 KB.)
const REGISTRY: u64 = 4 << 20;
/// The most of a language's names, or of the languages' list, that is read.
/// (German's names of the layouts are 95 KB, the list 900 KB.)
const NAMES: u64 = 2 << 20;

/// A layout, or one of its variants.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub layout: String,
    /// Empty for the layout itself.
    pub variant: String,
    /// "English (Dvorak)", in the language asked for where it has one.
    pub name: String,
    pub english: String,
    /// Only the registry's extras have it.
    pub rare: bool,
    /// Where it is used ("GB"), and for which languages ("eng"): a
    /// variant's own, or else its layout's.
    pub countries: Vec<String>,
    pub languages: Vec<String>,
}

impl Entry {
    pub fn is(&self, layout: &str, variant: &str) -> bool {
        self.layout == layout && self.variant == variant
    }
}

/// Where xkb's data is.
pub struct Places {
    /// The first with a layout has it.
    pub xkb: Vec<PathBuf>,
    /// `/usr/share`: the names' translations, the countries' and the
    /// languages'.
    pub share: PathBuf,
}

impl Places {
    pub fn here() -> Places {
        let set = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from);
        Places {
            xkb: [
                olo_xdg::user_config_home().map(|c| c.join("xkb")),
                olo_xdg::home_dir().map(|h| h.join(".xkb")),
                Some(set("XKB_CONFIG_EXTRA_PATH").unwrap_or_else(|| "/etc/xkb".into())),
                Some(set("XKB_CONFIG_ROOT").unwrap_or_else(|| "/usr/share/X11/xkb".into())),
            ]
            .into_iter()
            .flatten()
            .collect(),
            share: "/usr/share".into(),
        }
    }

    /// Whether a person has put a layout of their own where xkb looks for
    /// the one it calls `custom`.
    fn has_custom(&self) -> bool {
        self.xkb.iter().any(|folder| folder.join("symbols/custom").is_file())
    }
}

/// Every layout and variant, each layout before its variants, named in
/// `locale` ("de_DE"). Plain `us` is called `us`, Olo's own word for it:
/// whole sentences of Olo's have that word in them. Empty when xkb's
/// registry can't be read.
pub fn entries(places: &Places, locale: &str, us: &str) -> Vec<Entry> {
    // Each layout with its variants, in the order first met.
    let mut layouts: Vec<(String, Vec<Entry>)> = Vec::new();
    let custom = places.has_custom();
    for folder in &places.xkb {
        for file in ["evdev.xml", "evdev.extras.xml"] {
            let Some(xml) = reference::read_text(&folder.join("rules").join(file), REGISTRY) else { continue };
            for mut entry in read(&xml) {
                // (With no file of the person's own it types nothing.)
                if entry.layout == "custom" && !custom {
                    continue;
                }
                entry.rare = file != "evdev.xml";
                let i = layouts.iter().position(|(l, _)| *l == entry.layout).unwrap_or_else(|| {
                    layouts.push((entry.layout.clone(), Vec::new()));
                    layouts.len() - 1
                });
                let known = &mut layouts[i].1;
                if !known.iter().any(|e| e.variant == entry.variant) {
                    known.push(entry);
                }
            }
        }
    }
    let names = translations(&places.share, locale, "xkeyboard-config");
    for (_, entries) in &mut layouts {
        let own = entries.iter().find(|e| e.variant.is_empty()).map(|e| (e.countries.clone(), e.languages.clone())).unwrap_or_default();
        for entry in entries {
            if entry.is("us", "") {
                entry.name = us.to_owned();
            } else if let Some(name) = names.get(&entry.name) {
                entry.name.clone_from(name);
            }
            if entry.countries.is_empty() {
                entry.countries.clone_from(&own.0);
            }
            if entry.languages.is_empty() {
                entry.languages.clone_from(&own.1);
            }
        }
    }
    layouts.into_iter().flat_map(|(_, entries)| entries).collect()
}

/// What `layout` and `variant` are called: the names xkb has for them where
/// it doesn't list them.
pub fn called(entries: &[Entry], layout: &str, variant: &str) -> String {
    match entries.iter().find(|e| e.is(layout, variant)) {
        Some(entry) => entry.name.clone(),
        None if variant.is_empty() => layout.to_owned(),
        None => format!("{layout} ({variant})"),
    }
}

/// What each country and language is called, by its code, the name to show
/// first: in the language asked for, then in English.
#[derive(Debug, Clone, Default)]
pub struct Regions {
    pub countries: HashMap<String, Vec<String>>,
    pub languages: HashMap<String, Vec<String>>,
}

/// The regions of `entries` named in `locale`. The countries' English
/// names come with every computer's time zones, and the rest with the
/// `iso-codes` package where it is installed.
pub fn regions(places: &Places, locale: &str, entries: &[Entry]) -> Regions {
    let named = |list: &str, codes: fn(&Entry) -> &[String], code: &str| {
        let mut found: HashMap<String, Vec<String>> = HashMap::new();
        let wanted: HashSet<&str> = entries.iter().flat_map(codes).map(String::as_str).collect();
        let Some(text) = reference::read_text(&places.share.join(format!("iso-codes/json/iso_{list}.json")), NAMES) else { return found };
        let Ok(mut lists) = serde_json::from_str::<HashMap<String, Vec<HashMap<String, String>>>>(&text) else { return found };
        let names = translations(&places.share, locale, &format!("iso_{list}"));
        for item in lists.remove(list).unwrap_or_default() {
            let Some(code) = item.get(code).filter(|c| wanted.contains(c.as_str())) else { continue };
            // (Its everyday name before its formal one: "Bolivia".)
            let english = ["common_name", "name"].into_iter().filter_map(|key| item.get(key)).filter(|name| !name.is_empty());
            let translated = english.clone().filter_map(|name| names.get(name));
            let mut all: Vec<String> = Vec::new();
            for name in translated.chain(english) {
                if !all.contains(name) {
                    all.push(name.clone());
                }
            }
            if !all.is_empty() {
                found.insert(code.clone(), all);
            }
        }
        found
    };
    let mut regions = Regions { countries: named("3166-1", |e| &e.countries, "alpha_2"), languages: named("639-3", |e| &e.languages, "alpha_3") };
    let zones = reference::read_text(&places.share.join("zoneinfo/iso3166.tab"), REGISTRY).unwrap_or_default();
    for (code, name) in zones.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('\t')) {
        let all = regions.countries.entry(code.to_owned()).or_default();
        if !all.iter().any(|n| n == name) {
            all.push(name.to_owned());
        }
    }
    regions
}

/// A registry's layouts and variants. What isn't well formed reads as far
/// as it is.
fn read(xml: &str) -> Vec<Entry> {
    let mut reader = quick_xml::Reader::from_str(xml);
    // The elements open now, and the layout they are in.
    let mut open: Vec<String> = Vec::new();
    let mut layout = String::new();
    // (What its `configItem` says of it, by the element.)
    let mut said: HashMap<String, Vec<String>> = HashMap::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let element: &str = e.local_name().into_inner();
                if element == "configItem" {
                    said.clear();
                } else {
                    said.entry(element.to_owned()).or_default().push(String::new());
                }
                open.push(element.to_owned());
            }
            Ok(Event::Text(t)) => {
                if let Some(text) = open.last().and_then(|e| said.get_mut(e)).and_then(|texts| texts.last_mut()) {
                    text.push_str(&t);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(text) = open.last().and_then(|e| said.get_mut(e)).and_then(|texts| texts.last_mut()) {
                    text.push_str(quick_xml::escape::resolve_predefined_entity(&r).unwrap_or_default());
                }
            }
            Ok(Event::End(_)) => {
                if open.pop().is_none_or(|e| e != "configItem") {
                    continue;
                }
                let mut texts = |element: &str| said.remove(element).unwrap_or_default().into_iter().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
                let Some(name) = texts("name").next() else { continue };
                let variant = match open.last().map(String::as_str) {
                    Some("layout") => {
                        layout.clone_from(&name);
                        String::new()
                    }
                    Some("variant") => name,
                    _ => continue,
                };
                let english = texts("description").next().unwrap_or_default();
                let (countries, languages) = (texts("iso3166Id").collect(), texts("iso639Id").collect());
                out.push(Entry { layout: layout.clone(), variant, name: english.clone(), english, rare: false, countries, languages });
            }
            Ok(Event::Eof) | Err(_) => return out,
            _ => {}
        }
    }
}

/// The messages of `package` (`xkeyboard-config`: the layouts' names) in
/// `locale`'s language, by the English ones.
fn translations(share: &Path, locale: &str, package: &str) -> HashMap<String, String> {
    let language = locale.split(['_', '.', '@']).next().unwrap_or_default();
    let read = |l: &str| {
        let plain = !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        plain.then(|| reference::read_bytes(&share.join("locale").join(l).join(format!("LC_MESSAGES/{package}.mo")), NAMES)).flatten()
    };
    read(locale).or_else(|| read(language)).and_then(|mo| messages(&mo)).unwrap_or_default()
}

/// A GNU message catalog's messages. (Its header: the magic number, a
/// revision, how many there are, and where the tables of the originals and
/// of the translations are, each a length and an offset a message.)
fn messages(mo: &[u8]) -> Option<HashMap<String, String>> {
    let word = |at: usize| mo.get(at..at.checked_add(4)?).map(|b| [b[0], b[1], b[2], b[3]]);
    let big = match word(0)? {
        [0xde, 0x12, 0x04, 0x95] => false,
        [0x95, 0x04, 0x12, 0xde] => true,
        _ => return None,
    };
    let number = |at: usize| word(at).map(|b| if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) } as usize);
    let (count, originals, translations) = (number(8)?, number(12)?, number(16)?);
    let text = |table: usize, i: usize| {
        let at = table.checked_add(i.checked_mul(8)?)?;
        let (length, start) = (number(at)?, number(at.checked_add(4)?)?);
        String::from_utf8(mo.get(start..start.checked_add(length)?)?.to_vec()).ok()
    };
    // (No more than the file has room for, whatever it says.)
    (0..count.min(mo.len() / 16)).map(|i| Some((text(originals, i)?, text(translations, i)?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xkbConfigRegistry SYSTEM "xkb.dtd">
<xkbConfigRegistry version="1.1">
  <modelList><model><configItem><name>pc105</name><description>Generic</description></configItem></model></modelList>
  <layoutList>
    <layout>
      <configItem><name>us</name><!-- shown --><shortDescription>en</shortDescription><description>English (US)</description>
        <countryList><iso3166Id>US</iso3166Id></countryList><languageList><iso639Id>eng</iso639Id></languageList></configItem>
      <variantList>
        <variant><configItem><name>dvorak</name><description>English (Dvorak)</description></configItem></variant>
        <variant><configItem><name>chr</name><description>Cherokee &amp; more</description><languageList><iso639Id>chr</iso639Id></languageList></configItem></variant>
      </variantList>
    </layout>
    <layout><configItem><name>custom</name><description>A user-defined custom Layout</description></configItem></layout>
    <layout><configItem><name>au</name><description>English (Australia)</description></configItem></layout>
  </layoutList>
  <optionList><group><configItem><name>grp</name><description>Switching</description></configItem></group></optionList>
</xkbConfigRegistry>"#;

    const EXTRAS: &str = r#"<xkbConfigRegistry><layoutList><layout>
      <configItem popularity="exotic"><name>us</name><description>English (US)</description></configItem>
      <variantList><variant><configItem><name>3l</name><description>English (3l)</description></configItem></variant></variantList>
    </layout></layoutList></xkbConfigRegistry>"#;

    fn put(root: &Path, path: &str, bytes: impl AsRef<[u8]>) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// A message catalog as msgfmt makes one.
    fn catalog(messages: &[(&str, &str)]) -> Vec<u8> {
        let mut head: Vec<u32> = vec![0x9504_12de, 0, messages.len() as u32, 28, 28 + 8 * messages.len() as u32, 0, 0];
        let mut at = 28 + 16 * messages.len();
        let mut strings = Vec::new();
        for text in messages.iter().map(|m| m.0).chain(messages.iter().map(|m| m.1)) {
            head.extend([text.len() as u32, at as u32]);
            strings.extend(text.bytes().chain([0]));
            at += text.len() + 1;
        }
        head.into_iter().flat_map(u32::to_le_bytes).chain(strings).collect()
    }

    /// Every layout is offered once with all its variants, in the person's
    /// language, a private one among them. Without this Dvorak couldn't be
    /// chosen at all.
    #[test]
    fn every_layout_is_listed_with_its_variants_by_name() {
        let dir = crate::test_dir::new("xkb-registry-");
        let root = dir.path();
        put(root, "xkb/rules/evdev.xml", MAIN);
        put(root, "xkb/rules/evdev.extras.xml", EXTRAS);
        put(root, "own/rules/evdev.xml", "<xkbConfigRegistry><layoutList><layout><configItem><name>mine</name><description>Mine</description></configItem></layout></layoutList></xkbConfigRegistry>");
        let de = "share/locale/de/LC_MESSAGES/xkeyboard-config.mo";
        put(root, de, catalog(&[("English (Dvorak)", "Englisch (Dvorak)"), ("English (US)", "English (USA)")]));
        let places = Places { xkb: vec![root.join("own"), root.join("missing"), root.join("xkb")], share: root.join("share") };
        let listed = |locale: &str| entries(&places, locale, "Englisch (USA)").into_iter().map(|e| (format!("{} {}", e.layout, e.variant), e.name)).collect::<Vec<_>>();
        let expected = [("mine ", "Mine"), ("us ", "Englisch (USA)"), ("us dvorak", "Englisch (Dvorak)"), ("us chr", "Cherokee & more"), ("us 3l", "English (3l)"), ("au ", "English (Australia)")];
        assert_eq!(listed("de_DE"), expected.map(|(id, name)| (id.to_owned(), name.to_owned())));
        assert_eq!(listed("en_US")[2].1, "English (Dvorak)");
        // A variant is found by its layout's country and language, unless
        // it has its own. Only the extras' are rare.
        let found = entries(&places, "de_DE", "Englisch (USA)");
        let dvorak = found.iter().find(|e| e.is("us", "dvorak")).unwrap();
        assert_eq!((dvorak.english.as_str(), dvorak.countries.as_slice(), dvorak.languages.as_slice()), ("English (Dvorak)", &["US".to_owned()][..], &["eng".to_owned()][..]));
        assert_eq!(found.iter().find(|e| e.is("us", "chr")).unwrap().languages, ["chr"]);
        assert_eq!(found.iter().filter(|e| e.rare).map(|e| e.variant.as_str()).collect::<Vec<_>>(), ["3l"]);
        // The person's own layout, once they have made one.
        put(root, "own/symbols/custom", "");
        assert!(entries(&places, "en", "English (US)").iter().any(|e| e.layout == "custom"));
        std::fs::remove_file(root.join("own/symbols/custom")).unwrap();

        // A damaged catalog leaves the English names; a registry cut short
        // still has what came before the cut.
        let good = std::fs::read(root.join(de)).unwrap();
        for cut in 0..good.len() {
            put(root, de, &good[..cut]);
            assert_eq!(listed("de_DE").len(), expected.len());
        }
        put(root, "xkb/rules/evdev.xml", &MAIN[..MAIN.find("<!-- shown").unwrap()]);
        put(root, "xkb/rules/evdev.extras.xml", &MAIN[..MAIN.find("<variant><configItem><name>chr").unwrap()]);
        assert_eq!(entries(&places, "en", "English (US)").iter().map(|e| e.variant.as_str()).collect::<Vec<_>>(), ["", "", "dvorak"]);
    }

    /// A country is found by the name a person has for it, in their
    /// language where the computer has it, and in English on one without
    /// iso-codes.
    #[test]
    fn countries_and_languages_have_names_with_iso_codes_and_without() {
        let dir = crate::test_dir::new("regions-");
        let root = dir.path();
        let places = Places { xkb: Vec::new(), share: root.to_owned() };
        let entry = Entry { countries: vec!["GB".into(), "BO".into(), "XK".into()], languages: vec!["eng".into()], ..Default::default() };
        let names = || regions(&places, "de_DE", std::slice::from_ref(&entry));
        put(root, "zoneinfo/iso3166.tab", "# tz's\nBO\tBolivia\nGB\tBritain (UK)\n");
        assert_eq!((names().countries["GB"].as_slice(), names().languages.len()), (&["Britain (UK)".to_owned()][..], 0));

        put(
            root,
            "iso-codes/json/iso_3166-1.json",
            r#"{"3166-1":[{"alpha_2":"GB","name":"United Kingdom"},{"alpha_2":"BO","name":"Bolivia, Plurinational State of","common_name":"Bolivia"},{"alpha_2":"DE","name":"Germany"},{"alpha_2":"XK"}]}"#,
        );
        put(root, "iso-codes/json/iso_639-3.json", r#"{"639-3":[{"alpha_3":"eng","name":"English"}]}"#);
        put(root, "locale/de/LC_MESSAGES/iso_3166-1.mo", catalog(&[("Bolivia", "Bolivien"), ("United Kingdom", "Vereinigtes Königreich")]));
        assert_eq!(names().countries["GB"], ["Vereinigtes Königreich", "United Kingdom", "Britain (UK)"]);
        assert_eq!(names().countries["BO"], ["Bolivien", "Bolivia", "Bolivia, Plurinational State of"]);
        // (Neither the one nobody asked for, nor the one without a name.)
        assert_eq!((names().languages["eng"].as_slice(), names().countries.len()), (&["English".to_owned()][..], 2));
    }
}
