//! Notification settings (`notifications.json` in Olo's config
//! directory): Do Not Disturb, how the history fades, and what each app
//! may do. olo-notifications reads them (again whenever the file
//! changes); Preferences ▸ Notifications and Deskbar's menu write them.
//!
//! And [`NoteLook`]: what an app may say, beyond the spec, so its
//! notification looks its part (the `x-olo-*` hints in [`hint`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Olo's notifications' own interface, beside the desktop's: on the bus
/// name `org.freedesktop.Notifications` (`CONTROL_BUS`), at `CONTROL_PATH`:
/// `List`, `SetRead`, `VisitedSite`… (olo-notifications' `server.rs`).
pub const CONTROL_BUS: &str = "org.freedesktop.Notifications";
pub const CONTROL_PATH: &str = "/com/olodesktop/Notifications";
pub const CONTROL: &str = "com.olodesktop.Notifications1";
/// The service can hide an app's banners until it finishes taking a picture.
pub const CAPTURE_HOLD: &str = "x-olo-capture-hold";

/// Older releases stored mute rules and history under this sender name.
pub const TOKEN_MANAGER_SENDER: &str = "Token Pool";

/// What `olo-airplay` sends its notifications as, a Chromecast's too:
/// releases before Chromecasts stored mute rules and history under it.
pub const AIRPLAY_SENDER: &str = "AirPlay";

/// A sender's name as a person reads it: the one of today for Token
/// Manager and for AirPlay & Chromecast, whose notifications are still
/// sent and filed under an older one; any other name as it is.
pub fn shown_sender(stored: &str) -> &str {
    match stored {
        TOKEN_MANAGER_SENDER => "Token Manager",
        AIRPLAY_SENDER => "AirPlay & Chromecast",
        _ => stored,
    }
}

/// The option a StyledEdit notice's click and its Show button start
/// StyledEdit with: `--show-saved=` and the receipt of the save it tells
/// of, 64 lowercase hex digits.
pub const SHOW_SAVED: &str = "--show-saved=";

/// The receipt of a Save All notice's Show in Tracker
/// (`--show-saved=RECEIPT`, StyledEdit's and Viewer's), in one argument so
/// older builds never read it as a filename: 64 lowercase hex digits.
pub fn saved_receipt(args: &[String]) -> Option<&str> {
    styled_edit_receipt(args)
}

/// StyledEdit takes the receipt in one argument so older builds never
/// read it as a filename.
pub fn styled_edit_receipt(args: &[String]) -> Option<&str> {
    let [arg] = args else { return None };
    let id = arg.strip_prefix(SHOW_SAVED)?;
    (id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    /// Do Not Disturb, turned on by hand: nothing pops up or sounds
    /// (errors still show); everything goes to the history.
    pub dnd: bool,
    /// When a Do Not Disturb turned on for a while ends (seconds since
    /// the epoch); None: until turned off.
    pub dnd_until: Option<u64>,
    /// Do Not Disturb every day between these times (minutes after
    /// midnight, local time; the end may be the next morning).
    pub schedule: Option<(u16, u16)>,
    /// Do Not Disturb while the screen is shared (`SharingState`, or
    /// shown live on a television) or recorded (a recording going
    /// on the display), and stricter: errors wait in the history too, and
    /// banners on screen when it starts go.
    pub while_sharing: bool,
    /// How long a notification stays (seconds) when its app leaves it to us;
    /// 0: no banners at all but errors ("Never").
    pub seconds: u32,
    /// By app name, as apps give it.
    pub apps: BTreeMap<String, AppNotifications>,
    /// How the History window shows them.
    pub view: HistoryView,
    /// The history fades as it ages, the newest strongest, and each
    /// notification goes once it has faded away.
    pub fade: bool,
    /// Over how long (minutes).
    pub fade_minutes: u32,
    /// One arriving while another of the same app with the same title
    /// and text is still active (a banner up, or unread in the history)
    /// takes its place: the earlier one goes.
    pub one_of_each: bool,
    /// The colour of the count on Deskbar's bell (None: the look's own,
    /// its red). Ben, 2026-11-18: "add the ability to customize the
    /// color of the notifications badge in the deskbar tray (the one
    /// with the bell)".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<olo_theme::Hue>,
}

/// The History window's views (its View menu).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryView {
    /// Newest first under day headings.
    #[default]
    List,
    /// Under their apps, each group folding away.
    Apps,
    /// A grid of cards.
    Cards,
    /// The same app and title stacked into one, with a count.
    Conversations,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        NotificationSettings {
            dnd: false,
            dnd_until: None,
            schedule: None,
            while_sharing: true,
            seconds: 6,
            apps: BTreeMap::new(),
            view: HistoryView::List,
            fade: true,
            fade_minutes: 60,
            one_of_each: true,
            badge: None,
        }
    }
}

/// What one app's notifications may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppNotifications {
    /// Pop up on screen.
    pub banners: bool,
    pub sounds: bool,
    /// Kept in the history (and counted in Deskbar).
    pub history: bool,
}

impl Default for AppNotifications {
    fn default() -> Self {
        AppNotifications { banners: true, sounds: true, history: true }
    }
}

impl AppNotifications {
    /// Off altogether.
    pub fn blocked(&self) -> bool {
        !self.banners && !self.sounds && !self.history
    }
}

impl NotificationSettings {
    pub fn app(&self, name: &str) -> AppNotifications {
        self.apps.get(name).copied().unwrap_or_default()
    }

    /// A website's (`name`) shown through its browser (`via`): its own
    /// choices if it has any, else the browser's.
    pub fn app_via(&self, name: &str, via: Option<&str>) -> AppNotifications {
        match (self.apps.get(name), via) {
            (Some(a), _) => *a,
            (None, Some(v)) => self.app(v),
            (None, None) => AppNotifications::default(),
        }
    }

    /// How strongly a notification `age` seconds old shows in the
    /// history: 1 new, falling slowly at first, then faster, to 0 when it
    /// has faded away (always 1 with fading off).
    pub fn strength(&self, age: u64) -> f32 {
        fade_strength(self.fade.then_some(self.fade_minutes), age)
    }

    /// Whether a notification `age` seconds old has faded away.
    pub fn faded(&self, age: u64) -> bool {
        self.fade && age >= self.fade_minutes.max(1) as u64 * 60
    }

    /// Whether Do Not Disturb is on now: `now` in seconds since the epoch,
    /// `minute` the local time of day in minutes.
    pub fn quiet(&self, now: u64, minute: u16) -> bool {
        let by_hand = self.dnd && self.dnd_until.is_none_or(|t| now < t);
        let scheduled = self.schedule.is_some_and(|(from, to)| match from.cmp(&to) {
            std::cmp::Ordering::Less => (from..to).contains(&minute),
            std::cmp::Ordering::Greater => minute >= from || minute < to,
            std::cmp::Ordering::Equal => false,
        });
        by_hand || scheduled
    }

    pub fn path() -> std::path::PathBuf {
        olo_xdg::config_dir().join("notifications.json")
    }

    // Large enough for thousands of application rules. Check the bytes
    // read as well as the size reported before the read.
    const MAX_BYTES: u64 = 8 * 1024 * 1024;

    /// A missing file means the defaults. A failed read must stop an
    /// edit before it overwrites settings the caller couldn't read.
    pub fn try_load() -> std::io::Result<Self> {
        use std::{
            fs::File,
            io::{self, Read as _},
            os::unix::fs::OpenOptionsExt as _,
        };
        let file = match File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(Self::path()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            result => result?,
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > Self::MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(Self::MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > Self::MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn load() -> NotificationSettings {
        Self::try_load().unwrap_or_default()
    }

    /// Publish a complete file. Editors hold the folder lock from the
    /// read through this rename.
    pub fn save(&self) -> std::io::Result<()> {
        use std::io::ErrorKind;
        let path = Self::path();
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(ErrorKind::InvalidData.into()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        if bytes.len() as u64 > Self::MAX_BYTES {
            return Err(ErrorKind::InvalidData.into());
        }
        crate::updates::write_atomic(&path, &bytes)
    }
}

/// The hints an app may add to a notification (`Notify`'s hints) to say
/// how it should look. All are optional; the service reads the standard
/// ones too (`image-path`, `category`, …).
pub mod hint {
    /// "#rrggbb": the app's colour, for the card's band and badge.
    pub const ACCENT: &str = "x-olo-accent";
    /// A line under the title: who it's from, a channel, an album.
    pub const SUBTITLE: &str = "x-olo-subtitle";
    /// A short tag beside the title ("PR #42", "3 new").
    pub const BADGE: &str = "x-olo-badge";
    /// Label and value pairs shown as a little table (`a(ss)` or `a{ss}`).
    pub const FIELDS: &str = "x-olo-fields";
    /// A picture (a path) to show large: a screenshot, a photo.
    pub const IMAGE: &str = "x-olo-image";
    /// The local connector a saved capture came from. Older services
    /// ignore this hint and show the banner on the main display.
    pub const OUTPUT: &str = "x-olo-output";
    /// How it is laid out: [`NoteStyle`]'s names.
    pub const STYLE: &str = "x-olo-style";
    /// How big a card it wants in the history: [`CardSize`]'s names.
    pub const SIZE: &str = "x-olo-size";
    /// Where in the app it came from: a website, an account, a project.
    pub const SOURCE: &str = "x-olo-source";
    /// Haiku's notification types: information, important, error, progress.
    pub const TYPE: &str = "x-olo-type";
    /// What shows the thing it is about, whenever it's clicked: arguments
    /// (`as`) for the sending app's own program, one of Olo's (its
    /// `desktop-entry`), which the notifications centre starts with them
    /// when the notification is clicked and is no longer open at its app
    /// (it closed it as things moved on, or either of them started again
    /// since): Terminal's `--show-shell ID` brings up the window and the
    /// tab an agent's note was about. Open still, its `default` action is
    /// run as ever. The Rex app that ships with OTalk gives the arguments
    /// `olo-rex` takes, and is opened with them in its place.
    pub const SHOW: &str = "x-olo-show";
    /// While it runs, only the sending app knows which tab or pane a click
    /// should reveal, and whether that one is in front. No address or
    /// relaunch arguments travel in this hint: for a click after the app
    /// has quit, the notification says [`SHOW`] as well.
    pub const LIVE_TARGET: &str = "x-olo-live-target";
    /// The file a notification is about (a path, or a `file://` URI):
    /// its large picture pressed and dragged out of the notification is
    /// that file (a screenshot into a chat, a recording into a mail).
    /// Without it, a large picture (`IMAGE`) is dragged out as its own
    /// file. Only a picture or a video is dragged out so: a name that
    /// says it's one, of a file that is one (not a link to another).
    pub const FILE: &str = "x-olo-file";
    /// What each of its actions does of its own: for an action's key,
    /// arguments (`a{sas}`) for the sending app's own program, one of
    /// Olo's (its `desktop-entry`), which the notifications centre starts
    /// with them when that action is chosen, the app open or not (a
    /// screenshot's program ends once its picture is saved and the
    /// clipboard it held is taken; an action sent to it as it ended went
    /// unheard), the note then closed at its app but for a resident one.
    /// Its buttons stay where they would have gone once its app has gone.
    /// Only for an action needing nothing of the running app; a click is
    /// `SHOW`, for after. The program is to make sure of what it's asked
    /// to act on (Screenshot acts only on a file it saved itself, and
    /// only while it's still that file): what any program on the bus says
    /// it is, is what is started.
    pub const RUNS: &str = "x-olo-runs";
    /// The key of the action that stands apart from the rest, at the
    /// start of their row (as a BAlert's leftmost button with
    /// `B_OFFSET_SPACING`, a Cancel set apart from Save): a Delete away
    /// from the Copy a person reaches for.
    pub const APART: &str = "x-olo-apart";
    /// How long what its large picture shows plays, in seconds (`u`): a
    /// recording's, said on its picture ("▶ 0:04") as a player would.
    pub const LENGTH: &str = "x-olo-length";
    /// What its file (`FILE`) is, as its sender wrote it (`s`,
    /// `dev-ino-born`, [`FileId`]): the service takes the file only if
    /// it's still that (another given its name between the save and the
    /// note is not dragged out as it).
    pub const FILE_ID: &str = "x-olo-file-id";
    /// Its file and picture are shown, never handed on (`b`): a file its
    /// sender can't vouch for (Screenshot told of one it didn't save
    /// itself), which no drag offers as itself.
    pub const SHOWN_ONLY: &str = "x-olo-shown-only";
    /// It has no close box, and nobody can put it away (`b`): what is
    /// under way and must be answered by its buttons (the session's
    /// notice as it ends, whose Cancel is the way out). Taken only with
    /// `transient`, and only while its sender is on the bus: it goes
    /// with its sender, so nothing can leave one up for good.
    pub const NO_CLOSE: &str = "x-olo-no-close";
    /// Volume of the requested `sound-name` (`y`, percent of its recorded level).
    pub const SOUND_VOLUME: &str = "x-olo-sound-volume";
    /// Its actions are its answer (`b`): each shown as a button of the
    /// ordinary size, one above another where they don't fit side by
    /// side, and none left to its menu alone (the session's notice as
    /// it ends, its Quit and its Cancel). Three at most stand one above
    /// another; a note with more lays them out as any other.
    pub const ANSWERS: &str = "x-olo-answers";
}

/// The action of a Browser download notice that shows the saved file in
/// Tracker, and the word its entry in `hint::RUNS` starts with. The
/// file's whole path follows that word. Notifications shows the file
/// itself, so these two words are not arguments for Browser's program
/// as every other entry's are.
pub const REVEAL_ACTION: &str = "reveal";
pub const REVEAL: &str = "--reveal";

/// A file as it was when it was found: its device, its number there and
/// when it was made, in nanoseconds (where the file system doesn't say,
/// when it was last written: a number is given again once its file is
/// gone, and this tells the next one given it apart). Another file given
/// its name since (a screenshot deleted and taken again, which has the
/// first free name) is another file. Written `[dev, ino, born]`; said
/// `dev-ino-born` ([`FileId::parse`]: a saved file's actions carry it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileId(pub u64, pub u64, pub u64);

impl FileId {
    /// The file at `path` as it is now (a link followed); None if there
    /// is none.
    pub fn of(path: &std::path::Path) -> Option<FileId> {
        std::fs::metadata(path).ok().map(|m| FileId::of_meta(&m))
    }

    /// An open file's (`fstat`: the very file read, whatever has its
    /// name since).
    pub fn of_file(file: &std::fs::File) -> Option<FileId> {
        file.metadata().ok().map(|m| FileId::of_meta(&m))
    }

    /// What `m` says of its file.
    pub fn of_meta(m: &std::fs::Metadata) -> FileId {
        use std::os::unix::fs::MetadataExt as _;
        let nanos = |t: std::io::Result<std::time::SystemTime>| {
            t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs().wrapping_mul(1_000_000_000).wrapping_add(u64::from(d.subsec_nanos())))
        };
        FileId(m.dev(), m.ino(), nanos(m.created()).or_else(|| nanos(m.modified())).unwrap_or(0))
    }

    /// Whether the file at `path` is this one still, and a file of its
    /// own: its own entry, not a link to another, and that entry the file
    /// found then (another given its name since is another file). What a
    /// notification's picture may be handed on as (dragged out) is asked
    /// this first. It looks at the file system: on a worker, never on the
    /// thread that draws or takes the pointer.
    pub fn still_at(&self, path: &std::path::Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && FileId::of_meta(&m) == *self)
    }

    /// From `dev-ino-born` (its [`Display`](std::fmt::Display)).
    pub fn parse(s: &str) -> Option<FileId> {
        let mut parts = s.split('-').map(|p| (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse::<u64>().ok()).flatten());
        let id = FileId(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(id)
    }
}

impl std::fmt::Display for FileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}-{}", self.0, self.1, self.2)
    }
}

/// Whether a file's name says it is a picture or a video (what a
/// notification's file may be dragged out as: [`hint::FILE`]).
pub fn shows_as_media(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()) else { return false };
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "avif" | "heic" | "heif" | "jxl" | "svg" | "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "ogv")
}

/// How a notification is laid out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteStyle {
    /// Its picture square beside the text.
    #[default]
    Standard,
    /// From someone: their picture round, the body in a balloon
    /// (`im.*` categories, chat sites).
    Message,
    /// Something playing: the artwork large, the title and artist by it.
    Media,
}

impl NoteStyle {
    pub fn parse(s: &str) -> Option<NoteStyle> {
        match s {
            "standard" | "default" => Some(NoteStyle::Standard),
            "message" | "chat" => Some(NoteStyle::Message),
            "media" | "music" => Some(NoteStyle::Media),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            NoteStyle::Standard => "standard",
            NoteStyle::Message => "message",
            NoteStyle::Media => "media",
        }
    }
}

/// How big a card a notification wants in the history's Cards view
/// (`Auto`: as big as what it holds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardSize {
    #[default]
    Auto,
    /// Its title only, if it can.
    Small,
    /// One column.
    Medium,
    /// Two columns, with room for more of its body.
    Large,
}

impl CardSize {
    pub fn parse(s: &str) -> Option<CardSize> {
        match s {
            "auto" => Some(CardSize::Auto),
            "small" => Some(CardSize::Small),
            "medium" => Some(CardSize::Medium),
            "large" | "wide" => Some(CardSize::Large),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            CardSize::Auto => "auto",
            CardSize::Small => "small",
            CardSize::Medium => "medium",
            CardSize::Large => "large",
        }
    }
}

/// A recording whose contents the notification service checked against
/// the saved file. The name can have any extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedRecording {
    Mp4,
    Gif,
}

/// What a notification says about how it looks, from its hints (and,
/// for a browser's, from the website it came from).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteLook {
    /// The app's (or site's) colour.
    pub accent: Option<[u8; 3]>,
    pub subtitle: Option<String>,
    pub badge: Option<String>,
    pub fields: Vec<(String, String)>,
    /// A picture to show large (a path), and its size in pixels.
    pub image: Option<String>,
    pub image_size: Option<(u32, u32)>,
    /// The picture's file as the notification came (the service finds
    /// it): what shows is that file's picture, not that of another given
    /// its name since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_id: Option<FileId>,
    pub style: NoteStyle,
    pub size: CardSize,
    /// Where in the app it came from (a website's address, an account).
    pub source: Option<String>,
    /// The file it is about (a path, [`hint::FILE`]): what its large
    /// picture dragged out is; and that file as the notification came.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<SavedRecording>,
    /// The action that stands apart at the start of its row
    /// ([`hint::APART`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apart: Option<String>,
    /// How long what its large picture shows plays, in seconds
    /// ([`hint::LENGTH`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<u32>,
    /// Its file and picture are shown, never handed on
    /// ([`hint::SHOWN_ONLY`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shown_only: bool,
    /// Its actions are its answer, each a button ([`hint::ANSWERS`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub answers: bool,
    /// The default action has a target known only to the running sender.
    #[serde(skip)]
    pub live_target: bool,
}

impl NoteLook {
    /// Whether it says nothing beyond the standard.
    pub fn is_plain(&self) -> bool {
        *self == NoteLook::default()
    }

    /// The file its large picture, dragged out, is (and that file as the
    /// notification came): its own file where it says one
    /// ([`hint::FILE`]), else the picture's. None for a picture that
    /// isn't shown large or a file whose identity is unknown. The service
    /// checks the contents of recordings that have no media extension.
    pub fn dragged(&self) -> Option<(&str, FileId)> {
        // (Shown only, its sender couldn't vouch for it: never handed on.)
        if self.shown_only {
            return None;
        }
        self.image.as_ref()?;
        let (path, id) = match &self.file {
            Some(file) => (file.as_str(), self.file_id),
            None => (self.image.as_deref()?, self.image_id),
        };
        let id = id?;
        let recording = self.file.is_some() && self.recording.is_some();
        (path.starts_with('/') && (recording || shows_as_media(std::path::Path::new(path)))).then_some((path, id))
    }

    /// Its large picture as a card of Deskbar's Inbox shows it, small,
    /// and hands it on ([`CardPicture`]): where the picture drags out as a
    /// file ([`NoteLook::dragged`]) and its own file is known as it came.
    /// A picture that is only shown (a website's) has none: the card is
    /// for what the banner's picture could be dragged out as.
    pub fn card_picture(&self) -> Option<CardPicture> {
        let (file, file_id) = self.dragged()?;
        let image = self.image.as_deref().filter(|p| p.starts_with('/'))?;
        Some(CardPicture { image: image.to_owned(), image_id: self.image_id?, size: self.image_size, file: file.to_owned(), file_id })
    }
}

/// The picture on a card of Deskbar's Inbox: a notification's large
/// picture (a screenshot's), shown small, which drags out of the card as
/// its file, as it does out of the notification's banner. Both files as
/// the notification came ([`FileId`]): the card shows that file's
/// picture and hands on that file, never another given its name since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardPicture {
    /// The picture's file (a path), and its size in pixels where known.
    pub image: String,
    pub image_id: FileId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<(u32, u32)>,
    /// The file a drag of it hands on: the picture itself, or what it is
    /// a picture of (a recording).
    pub file: String,
    pub file_id: FileId,
}

/// "#rrggbb" (or "rrggbb", "#rgb") as a colour.
pub fn parse_color(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    let digits = |i: usize, n: usize| u8::from_str_radix(&h[i..i + n], 16).ok();
    match h.len() {
        6 if h.is_ascii() => Some([digits(0, 2)?, digits(2, 2)?, digits(4, 2)?]),
        3 if h.is_ascii() => Some([digits(0, 1)? * 17, digits(1, 1)? * 17, digits(2, 1)? * 17]),
        _ => None,
    }
}

/// The least an unread notification's mark shows (its dot beside its app
/// in Deskbar, on its Inbox card): it drains with age to this and stays,
/// until the notification is read. Nothing unread fades away.
pub const UNREAD_FLOOR: f32 = 0.3;

/// How strongly an unread notification's mark shows `age` seconds on:
/// [`fade_strength`], no less than [`UNREAD_FLOOR`].
pub fn unread_strength(fade_minutes: Option<u32>, age: u64) -> f32 {
    fade_strength(fade_minutes, age).max(UNREAD_FLOOR)
}

/// How strongly a read notification `age` seconds past its reading shows,
/// with the history fading over `fade_minutes` (None: it doesn't fade):
/// 1 new, falling slowly at first, then faster, to 0 when it's tidied
/// away.
pub fn fade_strength(fade_minutes: Option<u32>, age: u64) -> f32 {
    let Some(minutes) = fade_minutes else { return 1.0 };
    let t = (age as f32 / (minutes.max(1) as f32 * 60.0)).clamp(0.0, 1.0);
    1.0 - t.powf(1.6)
}

/// What olo-notifications tells Deskbar (a small JSON file in the
/// runtime directory, rewritten on every change).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationState {
    /// In the history and not yet read (clicked, opened or acted on).
    pub unread: u32,
    /// Do Not Disturb is on now (by hand or by its schedule).
    pub quiet: bool,
    /// The apps with notifications unread (Deskbar's dots).
    pub apps: Vec<NoteApp>,
    /// Unread, unsnoozed items, newest first. Their IDs address the
    /// notification service's existing Invoke, Dismiss and Snooze calls.
    pub cards: Vec<InboxCard>,
    /// How the history fades (minutes; None: it doesn't), so each dot
    /// drains as its app's notifications fade.
    pub fade_minutes: Option<u32>,
    /// The colour of the bell's count (`NotificationSettings::badge`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<olo_theme::Hue>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// One thing to deal with, as Deskbar's Inbox widget shows it: a
/// notification not yet read (blue), or something waiting in an app
/// (red, `attention`: the app's own count on its Deskbar row).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCard {
    pub id: u32,
    pub app: String,
    /// Names its icon may have, the likeliest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<String>,
    pub title: String,
    pub detail: String,
    pub attention: bool,
    /// When it came, in seconds since 1970.
    #[serde(default)]
    pub time: u64,
    /// It fades away over this many minutes from when it came (None: it
    /// stays: pinned, waiting in its app, or fading is off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_minutes: Option<u32>,
    /// Pinned in the history (stays put: never cleared by Clear All, never
    /// fades). Default false for cards written by older services.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Monotonic notification entry identity assigned when the entry was
    /// created: preserved across in-place `replaces_id` / tag updates,
    /// changed if withdrawn and reposted under a reused numeric `id`.
    /// Zero for waiting cards and for cards written by older services/helpers
    /// that did not emit pin information (Deskbar gates Clear All on every
    /// notification card carrying a non-zero `instance`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub instance: u64,
    /// Its picture, shown small on the card and dragged out of it as its
    /// file (a screenshot's: Ben, 2026-12-02, "it should still show a
    /// small thumbnail in that widget and i should be able to drag and
    /// drop from that widget"). None for most, and from older services.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<CardPicture>,
}

impl InboxCard {
    /// How strongly its dot shows at `now` ([`unread_strength`]): 1 new,
    /// draining to [`UNREAD_FLOOR`], where it stays (a card is unread).
    pub fn strength(&self, now: u64) -> f32 {
        unread_strength(self.fade_minutes, now.saturating_sub(self.time))
    }

    /// Whether its dot is still draining at `now` (drawn again as it
    /// does; at its floor there's nothing more to draw).
    pub fn draining(&self, now: u64) -> bool {
        self.fade_minutes.is_some() && fade_strength(self.fade_minutes, now.saturating_sub(self.time)) > UNREAD_FLOOR
    }
}

/// What an app says is waiting in it (its count and urgency on its
/// Deskbar row), apart from its notifications: Deskbar writes them
/// ([`Attention::path`]), the notification service keeps one red item
/// for each.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    pub app: String,
    pub count: u64,
    pub urgent: bool,
    /// Each thing waiting and where it is, where the app says (an Olo
    /// app's own: `Waits`); none from one that only counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<Waits>,
    /// Deskbar gets the connection from the badge signal's header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<BadgeOwner>,
    /// A tray item exported by that same connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tray: Option<WaitingTray>,
}

/// A new session bus can assign the same unique name to a different app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadgeOwner {
    pub bus: String,
    pub sender: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingTray {
    pub path: String,
    /// Centre of the tray icon on the main display, in desktop points.
    pub at: (i32, i32),
}

/// One thing an app says is waiting in it, and where (Ben, 2026-11-19:
/// "when i click on the waiting app, e.g. terminal, it doesn't take me to
/// the specific terminal window + tab that has the activity"): what it is
/// ("Claude Code needs your answer"), where in the app ("Fix login
/// redirect": a tab, a conversation), and the app's command line that
/// shows it, as a notification's `show` (Terminal's `--show-shell 9`). Said
/// with the app's launcher badge, as its [`WAITS_PROPERTY`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Waits {
    pub what: String,
    pub place: String,
    pub shows: Vec<String>,
}

/// Deskbar reads this property of `com.canonical.Unity.LauncherEntry`'s
/// Update as a JSON array of [`Waits`]. Each array replaces the previous
/// one. Notifications runs only the commands Olo permits for its own apps.
pub const WAITS_PROPERTY: &str = "olo-waits";

impl Attention {
    pub fn path() -> std::path::PathBuf {
        crate::runtime::state_dir().join(format!("attention-{}.json", olo_xdg::display_name()))
    }
}

/// An app with notifications unread, as Deskbar finds it among its
/// applications.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteApp {
    /// Its desktop entry, when it said (`olo-terminal`, `com.slack.Slack`).
    pub desktop_entry: Option<String>,
    /// Its name as shown; a website's notes are its browser's.
    pub name: String,
    /// The newest unread one: (when, seconds since the epoch; its id).
    /// One arriving is newer than any before it.
    pub newest: (u64, u32),
    /// How many are unread.
    pub count: u32,
    /// When each unread one that fades came (seconds since the epoch; a
    /// pinned one doesn't fade, and isn't here).
    pub fading: Vec<u64>,
}

impl NoteApp {
    /// How fresh its notifications are now (`now`, seconds since the
    /// epoch), all together: each counts for 1/n, its strength as the
    /// history fades (pinned ones are whole). 1 while none has begun to
    /// fade (or without counts: an older service).
    pub fn freshness(&self, fade_minutes: Option<u32>, now: u64) -> f32 {
        if self.count == 0 {
            return 1.0;
        }
        let fading = self.fading.len().min(self.count as usize);
        let whole = (self.count as usize - fading) as f32;
        let faded: f32 = self.fading.iter().take(fading).map(|&t| unread_strength(fade_minutes, now.saturating_sub(t))).sum();
        ((whole + faded) / self.count as f32).clamp(0.0, 1.0)
    }
}

impl NotificationState {
    pub fn path() -> std::path::PathBuf {
        crate::runtime::state_dir().join(format!("notifications-{}.json", olo_xdg::display_name()))
    }

    pub fn load() -> Option<NotificationState> {
        std::fs::read_to_string(Self::path()).ok().and_then(|t| serde_json::from_str(&t).ok())
    }
}

#[cfg(test)]
mod tests;
