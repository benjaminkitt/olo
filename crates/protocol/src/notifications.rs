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

    pub fn load() -> NotificationSettings {
        std::fs::read_to_string(Self::path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Write them (atomically: readers never see half a file).
    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.new");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default())?;
        std::fs::rename(tmp, path)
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
    /// run as ever.
    pub const SHOW: &str = "x-olo-show";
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
}

impl NoteLook {
    /// Whether it says nothing beyond the standard.
    pub fn is_plain(&self) -> bool {
        *self == NoteLook::default()
    }

    /// The file its large picture, dragged out, is (and that file as the
    /// notification came): its own file where it says one
    /// ([`hint::FILE`]), else the picture's. None for a picture that
    /// isn't shown large, a file that isn't a picture or a video by its
    /// name ([`shows_as_media`]), or one not known as it came (kept from
    /// before files were, or not there yet when it came): nothing says
    /// it may be dragged that can't be.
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
        (path.starts_with('/') && shows_as_media(std::path::Path::new(path))).then_some((path, id))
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    pub app: String,
    pub count: u64,
    pub urgent: bool,
    /// Each thing waiting and where it is, where the app says (an Olo
    /// app's own: `Waits`); none from one that only counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<Waits>,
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

/// The launcher badge's property (`com.canonical.Unity.LauncherEntry`'s
/// Update) saying what waits in an Olo app: its [`Waits`], as JSON; sent
/// whole each time (`[]`: nothing named), absent from other apps'.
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
mod tests {
    use super::*;

    /// The bell's count is the look's own colour until a hue is chosen,
    /// and settings from before it read as they were.
    #[test]
    fn the_bells_count_in_a_hue() {
        let s: NotificationSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.badge, None);
        assert!(!serde_json::to_string(&s).unwrap().contains("badge"), "nothing written while it's the look's own");
        let s: NotificationSettings = serde_json::from_str(r#"{"badge": "teal"}"#).unwrap();
        assert_eq!(s.badge, Some(olo_theme::Hue::Teal));
        let state = NotificationState { unread: 2, badge: s.badge, ..Default::default() };
        let back: NotificationState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back.badge, Some(olo_theme::Hue::Teal));
        assert_eq!(serde_json::from_str::<NotificationState>(r#"{"unread": 1}"#).unwrap().badge, None);
    }

    #[test]
    fn do_not_disturb() {
        let mut s = NotificationSettings::default();
        assert!(!s.quiet(1000, 600));
        s.dnd = true;
        assert!(s.quiet(1000, 600));
        s.dnd_until = Some(2000);
        assert!(s.quiet(1999, 600) && !s.quiet(2000, 600));
        s.dnd = false;
        // 22:00 to 07:00, across midnight.
        s.schedule = Some((22 * 60, 7 * 60));
        assert!(s.quiet(0, 23 * 60) && s.quiet(0, 60) && !s.quiet(0, 7 * 60) && !s.quiet(0, 12 * 60));
        // 13:00 to 14:00.
        s.schedule = Some((13 * 60, 14 * 60));
        assert!(s.quiet(0, 13 * 60 + 30) && !s.quiet(0, 14 * 60));
        // Quiet while sharing the screen unless asked not to, settings
        // from before it was a choice too.
        assert!(NotificationSettings::default().while_sharing);
        let old: NotificationSettings = serde_json::from_str(r#"{"dnd": false, "seconds": 6}"#).unwrap();
        assert!(old.while_sharing);
    }

    #[test]
    fn apps_default_to_everything() {
        let mut s = NotificationSettings::default();
        assert_eq!(s.app("Mail"), AppNotifications::default());
        s.apps.insert("Mail".into(), AppNotifications { banners: false, sounds: false, history: false });
        assert!(s.app("Mail").blocked());
        let back: NotificationSettings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        // Older files, fewer fields.
        let partial: NotificationSettings = serde_json::from_str(r#"{"dnd": true}"#).unwrap();
        assert!(partial.dnd && partial.seconds == 6);
        assert!(partial.fade && partial.fade_minutes == 60, "fading on, over an hour, unless turned off");
    }

    #[test]
    fn a_site_falls_back_to_its_browser() {
        let mut s = NotificationSettings::default();
        let quiet = AppNotifications { banners: false, sounds: false, history: true };
        s.apps.insert("Google Chrome".into(), quiet);
        assert_eq!(s.app_via("GitHub", Some("Google Chrome")), quiet);
        s.apps.insert("GitHub".into(), AppNotifications::default());
        assert_eq!(s.app_via("GitHub", Some("Google Chrome")), AppNotifications::default());
        assert_eq!(s.app_via("Mail", None), AppNotifications::default());
    }

    #[test]
    fn fading() {
        let mut s = NotificationSettings { fade_minutes: 60, ..Default::default() };
        assert_eq!(s.strength(0), 1.0);
        // Slowly at first: still strong at a quarter of the way.
        assert!(s.strength(15 * 60) > 0.85);
        assert!(s.strength(30 * 60) < s.strength(15 * 60));
        assert_eq!(s.strength(3600), 0.0);
        assert!(!s.faded(3599) && s.faded(3600));
        s.fade = false;
        assert!(s.strength(100_000) == 1.0 && !s.faded(100_000));
    }

    #[test]
    fn an_apps_notifications_drain_together() {
        let now = 10_000;
        // Two new, one pinned: full.
        let mut app = NoteApp { count: 3, fading: vec![now, now - 5], ..Default::default() };
        assert!(app.freshness(Some(60), now) > 0.9999);
        // One of the two as old as marks get: its third is at the floor,
        // and stays there (it's unread: it doesn't fade away).
        app.fading[1] = now - 3600;
        assert!((app.freshness(Some(60), now) - (2.0 + UNREAD_FLOOR) / 3.0).abs() < 1e-6);
        app.fading[1] = 0;
        assert!((app.freshness(Some(60), now) - (2.0 + UNREAD_FLOOR) / 3.0).abs() < 1e-6);
        // All of an app's as old as that: its dot at the floor, no lower.
        let old_app = NoteApp { count: 2, fading: vec![now - 9000, now - 9000], ..Default::default() };
        assert_eq!(old_app.freshness(Some(60), now), UNREAD_FLOOR);
        // A card's dot: draining for the hour, then at its floor, still.
        let card = InboxCard { time: now - 1800, fade_minutes: Some(60), ..Default::default() };
        assert!(card.draining(now) && card.strength(now) > UNREAD_FLOOR && card.strength(now) < 1.0);
        assert!(!card.draining(now + 7200) && card.strength(now + 7200) == UNREAD_FLOOR);
        assert!(!InboxCard { time: now - 1800, ..Default::default() }.draining(now), "one that doesn't fade isn't draining");
        // Halfway through its fade: part of its third.
        app.fading[1] = now - 1800;
        let half = app.freshness(Some(60), now);
        assert!(half > 2.0 / 3.0 && half < 1.0);
        // Fading off, or an older service that didn't count: full.
        assert_eq!(app.freshness(None, now), 1.0);
        assert_eq!(NoteApp::default().freshness(Some(60), now), 1.0);
        // An older service's state still reads.
        let old: NotificationState = serde_json::from_str(r#"{"unread":1,"quiet":false,"apps":[{"name":"Slack","newest":[5,1]}]}"#).unwrap();
        assert_eq!((old.apps[0].count, old.fade_minutes), (0, None));
    }

    #[test]
    fn looks() {
        assert_eq!(parse_color("#25D366"), Some([0x25, 0xd3, 0x66]));
        assert_eq!(parse_color("f80"), Some([0xff, 0x88, 0x00]));
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(NoteStyle::parse("chat"), Some(NoteStyle::Message));
        assert_eq!(CardSize::parse("wide"), Some(CardSize::Large));
        assert!(NoteLook::default().is_plain());
        let look = NoteLook { badge: Some("PR #42".into()), fields: vec![("Branch".into(), "main".into())], ..Default::default() };
        let back: NoteLook = serde_json::from_str(&serde_json::to_string(&look).unwrap()).unwrap();
        assert_eq!(back, look);
        // (Nothing of a file written where there is none: a note kept before them reads the same.)
        assert!(!serde_json::to_string(&look).unwrap().contains("file"));
    }

    /// A card of Deskbar's Inbox has its notification's picture where that drags out as a file (a
    /// screenshot's; a recording's poster, handing on the video), both files as the notification came; a
    /// picture only shown, or one whose own file isn't known, has none. A card written before there were
    /// pictures reads as one without. And a file is "still" the one found only while its own entry is: not
    /// another given its name since, not a link to it.
    #[test]
    fn a_cards_picture_is_what_its_banner_drags_out() {
        let id = FileId(1, 2, 3);
        let shot = NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), image_id: Some(id), image_size: Some((2560, 1600)), ..Default::default() };
        let picture = shot.card_picture().unwrap();
        assert_eq!((picture.image.as_str(), picture.file.as_str(), picture.size), ("/home/a/Pictures/screenshot4.png", "/home/a/Pictures/screenshot4.png", Some((2560, 1600))));
        let video = NoteLook {
            image: Some("/home/a/.cache/olo/screenshot/poster.png".into()),
            image_id: Some(FileId(1, 8, 0)),
            file: Some("/home/a/Videos/Screen Recording.mp4".into()),
            file_id: Some(FileId(1, 9, 0)),
            ..Default::default()
        };
        let picture = video.card_picture().unwrap();
        assert_eq!((picture.image_id, picture.file.as_str(), picture.file_id), (FileId(1, 8, 0), "/home/a/Videos/Screen Recording.mp4", FileId(1, 9, 0)));
        assert_eq!(NoteLook { shown_only: true, ..shot.clone() }.card_picture(), None);
        assert_eq!(NoteLook { image_id: None, ..video.clone() }.card_picture(), None, "its poster's file isn't known as it came");
        let card = InboxCard { id: 7, picture: shot.card_picture(), ..Default::default() };
        let back: InboxCard = serde_json::from_str(&serde_json::to_string(&card).unwrap()).unwrap();
        assert_eq!(back, card);
        let old: InboxCard = serde_json::from_str(r#"{"id":7,"app":"Screenshot","title":"t","detail":"","attention":false}"#).unwrap();
        assert_eq!(old.picture, None);

        let scratch = crate::test_dir::new("card-");
        let dir = scratch.path();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"one").unwrap();
        let id = FileId::of(&path).unwrap();
        assert!(id.still_at(&path));
        let link = dir.join("link.png");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(!id.still_at(&link), "a link to it isn't a file of its own");
        std::fs::rename(&path, dir.join("trashed.png")).unwrap();
        assert!(!id.still_at(&path), "gone");
        std::fs::write(&path, b"two").unwrap();
        assert!(!id.still_at(&path), "another file given its name");
    }

    /// What a notification's picture dragged out is: its file where it says one, else the picture's own;
    /// only a picture or a video, by a whole path.
    #[test]
    fn what_a_picture_dragged_out_is() {
        let id = Some(FileId(1, 2, 3));
        let shot = NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), image_id: id, ..Default::default() };
        assert_eq!(shot.dragged(), Some(("/home/a/Pictures/screenshot4.png", FileId(1, 2, 3))));
        // A recording: its poster shown, its video dragged out.
        let video =
            NoteLook { image: Some("/home/a/.cache/olo/screenshot/poster.png".into()), file: Some("/home/a/Videos/Screen Recording.mp4".into()), file_id: Some(FileId(1, 9, 0)), ..Default::default() };
        assert_eq!(video.dragged(), Some(("/home/a/Videos/Screen Recording.mp4", FileId(1, 9, 0))));
        // Not a picture or a video, not a whole path, or no picture shown: nothing dragged.
        let key = NoteLook { image: Some("/home/a/p.png".into()), file: Some("/home/a/.ssh/id_ed25519".into()), file_id: id, ..Default::default() };
        assert_eq!(key.dragged(), None);
        assert_eq!(NoteLook { image: Some("p.png".into()), image_id: id, ..Default::default() }.dragged(), None);
        assert_eq!(NoteLook { file: Some("/home/a/v.mp4".into()), file_id: id, ..Default::default() }.dragged(), None);
        // Not known as it came (kept from before, or not there yet): nothing offered that would fail.
        assert_eq!(NoteLook { image: Some("/home/a/Pictures/screenshot4.png".into()), ..Default::default() }.dragged(), None);
        assert_eq!(NoteLook { file_id: None, ..video.clone() }.dragged(), None);
        // Shown only (its sender couldn't vouch for its file): never handed on, nor its picture as itself.
        assert_eq!(NoteLook { shown_only: true, ..video.clone() }.dragged(), None);
        assert_eq!(NoteLook { shown_only: true, ..shot.clone() }.dragged(), None);
        assert!(!serde_json::to_string(&shot).unwrap().contains("shown_only"));
        assert!(shows_as_media(std::path::Path::new("/a/B.PNG")) && shows_as_media(std::path::Path::new("/a/r.webm")) && !shows_as_media(std::path::Path::new("/a/notes.txt")));
        // Kept and read back as it was; a note from before them, without.
        let back: NoteLook = serde_json::from_str(&serde_json::to_string(&video).unwrap()).unwrap();
        assert_eq!(back, video);
        assert!(serde_json::to_string(&video).unwrap().contains(r#""file_id":[1,9,0]"#));
        let old: NoteLook = serde_json::from_str(r#"{"image":"/a.png","image_size":[4,3]}"#).unwrap();
        assert_eq!((old.image_id, old.file, old.file_id), (None, None, None));
    }

    /// A file is known as itself: another given its name since is another.
    #[test]
    fn a_file_is_known_from_another_of_its_name() {
        let scratch = crate::test_dir::new("file-id-");
        let dir = scratch.path();
        let path = dir.join("screenshot1.png");
        std::fs::write(&path, b"one").unwrap();
        let was = FileId::of(&path);
        assert!(was.is_some() && FileId::of(&path) == was);
        // Moved away (to the Trash, say), and another made under its name.
        std::fs::rename(&path, dir.join("kept.png")).unwrap();
        assert_eq!(FileId::of(&path), None);
        std::fs::write(&path, b"two").unwrap();
        assert!(FileId::of(&path).is_some() && FileId::of(&path) != was);
        // The open file's is the file's, whatever has its name since.
        let open = std::fs::File::open(&path).unwrap();
        let now = FileId::of(&path);
        std::fs::rename(&path, dir.join("moved.png")).unwrap();
        std::fs::write(&path, b"three").unwrap();
        assert!(FileId::of_file(&open) == now && FileId::of(&path) != now);
    }

    /// A file's identity said and read back (what a saved file's actions carry); nothing else reads as one.
    #[test]
    fn a_file_id_is_said_and_read_back() {
        let id = FileId(66305, 1_234_567, 1_764_312_345_123_456_789);
        assert_eq!(id.to_string(), "66305-1234567-1764312345123456789");
        assert_eq!(FileId::parse(&id.to_string()), Some(id));
        for bad in ["", "1-2", "1-2-3-4", "1--3", "a-2-3", "1-2-3 ", "-1-2-3", "+1-2-3", "1-2-99999999999999999999", "--record"] {
            assert_eq!(FileId::parse(bad), None, "{bad:?}");
        }
    }

    /// Upgrade compatibility of `InboxCard::pinned` and `InboxCard::instance`
    /// both ways: a new reader given a card without those fields reads it as
    /// unpinned with `instance == 0` (so Deskbar knows the producer was not
    /// pin-aware); an older reader (whose struct has neither field) ignores
    /// both when present; and false/zero fields are omitted on the wire.
    #[test]
    fn inbox_card_pinned_upgrade_compat() {
        // New Deskbar reading a card an older olo-notifications wrote (no `pinned` or `instance`).
        let old_json = r#"{"id":7,"app":"Rex","title":"Done","detail":"All pass","attention":false,"time":100}"#;
        let card: InboxCard = serde_json::from_str(old_json).unwrap();
        assert_eq!((card.id, card.pinned, card.instance, card.fade_minutes), (7, false, 0, None));
        // Unpinned card with instance 0 omits both `pinned` and `instance` when serialized.
        let unpinned_json = serde_json::to_string(&card).unwrap();
        assert!(!unpinned_json.contains("pinned") && !unpinned_json.contains("instance"), "defaults should omit fields: {unpinned_json}");

        // Pin-aware card serializes `"pinned":true` and `"instance":42`, round-trips on the
        // new type, and is ignored without error by an older reader without those fields.
        let pinned_card = InboxCard { pinned: true, instance: 42, ..card.clone() };
        let pinned_json = serde_json::to_string(&pinned_card).unwrap();
        assert!(pinned_json.contains(r#""pinned":true"#) && pinned_json.contains(r#""instance":42"#), "{pinned_json}");
        assert_eq!(serde_json::from_str::<InboxCard>(&pinned_json).unwrap(), pinned_card);

        #[derive(Debug, Deserialize, PartialEq, Eq)]
        struct OldInboxCard {
            id: u32,
            app: String,
            #[serde(default)]
            icons: Vec<String>,
            title: String,
            detail: String,
            attention: bool,
            #[serde(default)]
            time: u64,
            #[serde(default)]
            fade_minutes: Option<u32>,
        }
        let older: OldInboxCard = serde_json::from_str(&pinned_json).unwrap();
        assert_eq!((older.id, older.title.as_str(), older.attention), (7, "Done", false));

        // Inside NotificationState and Body::Inbox too.
        let state = NotificationState { unread: 1, cards: vec![pinned_card.clone()], ..Default::default() };
        let state_back: NotificationState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(state_back.cards, vec![pinned_card]);
    }
}
