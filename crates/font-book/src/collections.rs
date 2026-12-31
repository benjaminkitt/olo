//! Favorites, collections and tags follow a family through replacement
//! and removal. Editing one of them never rewrites a font.

use olo_kit::{Cx, store, tr, watch};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    Event, Message, Workspace,
    library::{self, Family, Font},
};

const MAX_FILE: u64 = 4 << 20;
pub const CLASSES: [&str; 6] = ["All classes", "Serif", "Sans serif", "Fixed width", "Script", "Other"];
pub const WEIGHTS: [u16; 10] = [0, 100, 200, 300, 400, 500, 600, 700, 800, 900];
// Check the letter repertoire directly. A script bit in OS/2 can cover
// several languages with different alphabets.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("All languages", ""),
    ("Arabic", "ابتثجحخدذرزسشصضطظعغفقكلمنهويآأإةىءؤئ"),
    ("Chinese", "中文汉字天地人山水日月"),
    ("Dutch", "abcdefghijklmnopqrstuvwxyzëï"),
    ("English", "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"),
    ("French", "abcdefghijklmnopqrstuvwxyzàâæçéèêëîïôœùûüÿ"),
    ("German", "abcdefghijklmnopqrstuvwxyzäöüßÄÖÜ"),
    ("Greek", "αβγδεζηθικλμνξοπρςστυφχψωάέήίόύώ"),
    ("Hebrew", "אבגדהוזחטיךכלםמןנסעףפץצקרשת"),
    ("Hindi", "अआइईउऊऋएऐओऔकखगघङचछजझञटठडढणतथदधनपफबभमयरलवशषसहािीुूृेैोौं्"),
    ("Italian", "abcdefghijklmnopqrstuvwxyzàèéìòù"),
    ("Japanese", "あいうえおかきくけこさしすせそアカサタナハマヤラワ日本語"),
    ("Korean", "가나다라마바사아자차카타파하한글"),
    ("Polish", "aąbcćdeęfghijklłmnńoóprsśtuwyzźż"),
    ("Portuguese", "abcdefghijklmnopqrstuvwxyzáâãàçéêíóôõú"),
    ("Russian", "абвгдеёжзийклмнопрстуфхцчшщъыьэюя"),
    ("Spanish", "abcdefghijklmnopqrstuvwxyzáéíóúüñ¿¡"),
    ("Thai", "กขคฆงจฉชซญฎฏฐฑฒณดตถทธนบปผฝพฟภมยรลวศษสหอฮะาิีุูเแไ"),
    ("Turkish", "abcçdefgğhıijklmnoöprsştuüvyzİ"),
    ("Ukrainian", "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя"),
];

#[derive(Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct Groups {
    pub favorites: BTreeSet<String>,
    pub collections: BTreeMap<String, BTreeSet<String>>,
    pub tags: BTreeMap<String, BTreeSet<String>>,
}

// Only the three membership lists go to the window. During a write,
// borrow other fields from the bounded file so even numeric IDs keep
// their exact representation.
#[derive(Serialize)]
struct CollectionFile<'a> {
    #[serde(flatten)]
    groups: &'a Groups,
    #[serde(flatten)]
    metadata: BTreeMap<String, &'a RawValue>,
}

pub enum Edit {
    Favorite(bool),
    Group { tag: bool, name: String, add: bool },
}

pub fn path() -> PathBuf {
    olo_xdg::config_dir().join("Font Book").join("collections.json")
}

impl Groups {
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::load(path).map(|(groups, _)| groups)
    }

    fn load(path: &Path) -> io::Result<(Self, Vec<u8>)> {
        let file = match open(path, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok((Self::default(), Vec::new())),
            Err(e) => return Err(e.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let groups = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        Ok((groups, bytes))
    }

    pub fn change(path: &Path, family: String, edit: Edit) -> io::Result<Self> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(dir)?;
        let lock = File::open(dir)?;
        if !store::lock_folder(&lock, Duration::from_secs(2))? {
            return Err(io::Error::other(tr!("Another window is updating the font collections.")));
        }
        let (mut groups, original) = Self::load(path)?;
        let mut metadata = BTreeMap::new();
        if !original.is_empty() {
            metadata = serde_json::from_slice(&original).map_err(io::Error::other)?;
            // The original collections format has no version marker.
            if metadata.contains_key("version") {
                return Err(io::Error::other(tr!("Unknown format. Update Olo.")));
            }
            for field in ["favorites", "collections", "tags"] {
                metadata.remove(field);
            }
        }
        match edit {
            Edit::Favorite(true) => {
                groups.favorites.insert(family);
            }
            Edit::Favorite(false) => {
                groups.favorites.remove(&family);
            }
            Edit::Group { tag, name, add } => {
                let list = if tag { &mut groups.tags } else { &mut groups.collections };
                let name = library::safe_name(&name);
                if name.is_empty() || name.chars().count() > 48 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if add {
                    list.entry(name).or_default().insert(family);
                } else if let Some(members) = list.get_mut(&name) {
                    members.remove(&family);
                    if members.is_empty() {
                        list.remove(&name);
                    }
                }
            }
        }
        let bytes = serde_json::to_vec_pretty(&CollectionFile { groups: &groups, metadata }).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(io::Error::other(tr!("The font collections file is full.")));
        }
        store::write_private(path, &bytes)?;
        Ok(groups)
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    pub class: usize,
    pub weight: usize,
    pub language: usize,
    pub collection: String,
    pub tag: String,
}

impl Query {
    pub fn filtered(&self, mut fonts: Vec<Font>, groups: &Groups, scope: usize, search: &str) -> Vec<Family> {
        let mut counts = HashMap::new();
        if scope == 6 {
            for face in &fonts {
                if face.source != library::Source::Removed {
                    *counts.entry(face.key.clone()).or_insert(0) += 1;
                }
            }
        }
        let class = CLASSES.get(self.class).unwrap_or(&CLASSES[0]);
        let weight = WEIGHTS.get(self.weight).copied().unwrap_or(0);
        let letters = LANGUAGES.get(self.language).map_or("", |l| l.1);
        let collection = groups.collections.get(&self.collection);
        let tag = groups.tags.get(&self.tag);
        let words = search.to_lowercase();
        let tagged: Vec<_> = groups.tags.iter().filter(|(name, _)| !words.is_empty() && name.to_lowercase().contains(&words)).collect();
        fonts.retain(|font| {
            let scoped = match scope {
                5 => groups.favorites.contains(&font.family),
                6 => counts.get(&font.key).copied().unwrap_or(0) > 1,
                7 => !font.issues.is_empty(),
                _ => true,
            };
            scoped
                && (*class == CLASSES[0] || *class == font.class || (*class == CLASSES[3] && font.mono))
                && (weight == 0 || font.supports_weight(weight))
                && collection.is_none_or(|members| members.contains(&font.family))
                && tag.is_none_or(|members| members.contains(&font.family))
                && letters.chars().all(|ch| font.covers(ch))
        });
        if tagged.is_empty() {
            return library::families(&fonts, scope, search);
        }
        let mut result = library::families(&fonts, scope, "");
        let matched = library::families(&fonts, scope, search).into_iter().map(|f| f.name).collect::<BTreeSet<_>>();
        result.retain(|f| matched.contains(&f.name) || tagged.iter().any(|(_, members)| members.contains(&f.name)));
        result
    }
}

impl Workspace {
    pub(super) fn update_groups(&mut self, edit: Option<Edit>, cx: &mut Cx<Self>) {
        if self.groups_busy {
            if edit.is_none() {
                self.reload_groups = true;
            }
            return;
        }
        let family = self.selected.as_ref().map(|f| f.family.clone());
        let file = path();
        if self.groups_watch.is_none() {
            let me = cx.messenger();
            self.groups_watch = watch::watch([file.clone()], move |_| {
                me.send(Message(Event::ReloadGroups));
            });
        }
        self.groups_busy = true;
        cx.work(
            move || {
                let groups = match (edit, family) {
                    (Some(edit), Some(name)) => Groups::change(&file, name, edit),
                    _ => Groups::read(&file),
                };
                groups.map(Arc::new)
            },
            |result| Message(Event::Groups(result)),
        );
        cx.invalidate();
    }
}
