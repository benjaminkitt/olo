//! Links in a terminal on the host (ARMADA-HOST-1 B): Super+click opens one on the person's
//! own computer, by the kit's opener, as Olo Rex Client's panes do (the link under the
//! pointer is found by the same code, `olo_rex_term::links`).
//!
//! While the key that opens links is held (`olo_kit::keys::opens_links`: Super, or the
//! command key), the link under the pointer is underlined and the pointer is a hand; an
//! address a program named for some words (OSC 8, which any program on any host may
//! name for any words) has its real address in a tip under it first. A click then opens
//! it, and the program never has the click; without the key, a click is the terminal's
//! as ever. Nothing is looked for while the key is up: a pointer moving over a terminal
//! costs nothing.
//!
//! What opens on the person's computer is the web's and mail's (`http`, `https`,
//! `mailto`), nothing else: never `file:`, a program's own scheme or `olo:`, which a
//! host's text could aim at the person's own computer. An address of the host's own
//! (`localhost`, a loopback or any address, however it is written: the `url` crate reads
//! it as a browser would) is the host's, and opens only where the host is this computer; a
//! far host's is said and not opened (a forward of its port is on the TODO).
//!
//! A path in the text is the host's file (request 89, path-click). In a terminal that
//! finds paths ([`TerminalView::finds_paths`]: an agent's, a person's, a job's) a path
//! (`/…`, `~/…`, `./…`, `../…`, and any word with a slash, `src/main.rs:12:5`, read
//! against the terminal's folder) or a `file:` address is asked of the host while the key
//! is held ([`super::TerminalEvent::LookPath`]), as a person's file manager asks it, and is
//! a link only once the host says it is there: a click then shows it in a file manager
//! ([`super::TerminalEvent::OpenPath`]), and so does the terminal's menu, Show in File
//! Manager. Nothing is opened that the host hasn't said is there, and nothing but a
//! person's click or choice opens anything; what opens is a file manager at the path the
//! host found, never a program. Elsewhere a path is said to be the host's.

use std::collections::HashMap;

use olo_kit::{Bounds, Cx, CursorStyle, ModifiersChangedEvent, MouseMoveEvent, Pixels, Point, agent, style};
use olo_rex_term::{
    links::{self, Hover, LinkTarget},
    settings::PADDING,
};

use super::{TermMsg, TerminalEvent, TerminalView};

/// A path a terminal's text names, to be asked of its host ([`TerminalEvent::LookPath`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathAsk {
    /// The link as written (the path, its `:line:col` taken off; or the whole `file:`
    /// address): what the answer is told by ([`TerminalView::path_looked`]).
    pub written: String,
    /// The path: full (`/…`), from home (`~/…`), or from the terminal's folder.
    pub path: String,
    /// The host a `file:` address names (`""`: none, the terminal's own); none for a path.
    pub host: Option<String>,
}

/// What a host has at a path asked: where it is, as its file managers name it (`~/…`),
/// and whether it is a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundPath {
    pub path: String,
    pub folder: bool,
}

/// What the host said of a path: what is there (none: nothing), or why it couldn't be
/// asked (in words: its daemon older than file managers, the host not connected, a path
/// out of its home).
pub type PathLook = Result<Option<FoundPath>, String>;

/// The paths of a terminal's text, as its host said of them.
#[derive(Default)]
pub(super) struct Paths {
    /// Whether its paths are asked of its host ([`TerminalView::finds_paths`]).
    pub(super) on: bool,
    /// A relative lookup in a shell belongs to the folder at its prompt.
    directory: Option<Result<String, olo_rex_vt::VtError>>,
    revision: u64,
    /// What the host said of each path asked (none yet: asked), by what was written; let
    /// go when the key that opens links is, and when the terminal shows another's text.
    looked: HashMap<String, Option<PathLook>>,
    /// Whether the key that opens links is held, the pointer over the terminal.
    held: bool,
    /// A path clicked (or chosen in the menu: `true`) before its host answered: shown when
    /// the answer says it is there.
    clicked: Option<(String, bool)>,
    /// The path the terminal's menu was opened on.
    menu: Option<PathAsk>,
}

impl Paths {
    /// What the host said `target` is, where it said it is there.
    fn found(&self, target: &LinkTarget) -> Option<&FoundPath> {
        match self.looked.get(&path_ask(target)?.written) {
            Some(Some(Ok(Some(found)))) => Some(found),
            _ => None,
        }
    }

    /// A click can still need its answer after Super is released.
    /// Retire an old hover before it can answer a later click.
    fn forget_hover(&mut self) {
        self.looked.clear();
        if self.clicked.is_none() {
            self.directory = None;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(super) fn forget(&mut self) {
        self.clicked = None;
        self.menu = None;
        self.forget_hover();
    }
}

/// The path `target` names, if it names one: a path in the text, or a `file:` address.
fn path_ask(target: &LinkTarget) -> Option<PathAsk> {
    match target {
        LinkTarget::FilePath { path, .. } => Some(PathAsk { written: path.clone(), path: path.clone(), host: None }),
        LinkTarget::Url(address) => {
            let (host, path) = links::parse_file_url(address)?;
            Some(PathAsk { written: address.clone(), path, host: Some(host.to_owned()) })
        }
    }
}

/// The key of a link's tip in the window.
const TIP: &str = "armada-link-goes";

/// What a link does when it is clicked with the key that opens links.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// Opened, at this address (as a browser reads what was written).
    Open(String),
    /// An address of the host's own, on a host that isn't this computer.
    HostsOwn(String),
    /// Not the web's or mail's: its scheme.
    Refused(String),
    /// A path in the text: the host's file.
    Path(String),
    /// A path the host has: shown in a file manager.
    Show(FoundPath),
}

/// Whether `url` names the machine it is read on: `localhost` and a name under it, a
/// loopback address (127.0.0.0/8, ::1) or the any-address a server listens on (0.0.0.0,
/// ::), however it is written (`http://2130706433/`, `http://[::ffff:127.0.0.1]/`,
/// `http://LOCALHOST.:3000/`).
fn hosts_own(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback() || v4.is_unspecified()),
        None => false,
    }
}

/// What a click on `target` does, the host being this computer (`here`) or not, and
/// what the host said is at the path it names (`found`).
fn verdict(target: &LinkTarget, here: bool, found: Option<&FoundPath>) -> Verdict {
    if let Some(found) = found {
        return Verdict::Show(found.clone());
    }
    let address = match target {
        LinkTarget::FilePath { path, .. } => return Verdict::Path(path.clone()),
        LinkTarget::Url(address) => address,
    };
    let scheme = || address.split_once(':').map_or_else(|| address.clone(), |(scheme, _)| format!("{}:", scheme.to_ascii_lowercase()));
    let Ok(url) = url::Url::parse(address) else { return Verdict::Refused(scheme()) };
    match url.scheme() {
        "http" | "https" if hosts_own(&url) && !here => Verdict::HostsOwn(url.to_string()),
        "http" | "https" | "mailto" => Verdict::Open(url.to_string()),
        other => Verdict::Refused(format!("{other}:")),
    }
}

/// What the tip under a link says: a named link's address (the words don't say it; for a
/// `file:` address the host has, the path it shows), or that an address is the host's
/// own; none for anything else.
fn tip_of(hover: &Hover, here: bool, found: Option<&FoundPath>) -> Option<String> {
    match verdict(&hover.target, here, found) {
        Verdict::HostsOwn(address) => Some(hosts_own_said(&links::tip_address(&address))),
        Verdict::Show(found) if hover.named => Some(found.path),
        Verdict::Open(address) if hover.named => Some(links::tip_address(&address)),
        Verdict::Refused(_) if hover.named => match &hover.target {
            LinkTarget::Url(address) => Some(links::tip_address(address)),
            LinkTarget::FilePath { .. } => None,
        },
        _ => None,
    }
}

fn hosts_own_said(address: &str) -> String {
    olo_kit::tr!("{} is the host’s own address: it isn’t opened here.", address)
}

impl TerminalView {
    /// The terminal's paths are asked of its host and shown in a file manager: an agent's,
    /// a person's or a job's terminal on a host.
    pub fn finds_paths(&mut self) {
        self.paths.on = true;
    }

    fn directory_report(&self) -> Result<String, olo_rex_vt::VtError> {
        // Allow for a percent-encoded path and its file URI authority.
        self.drawn.borrow().term.reported_directory(4 * olo_armada_proto::folders::MAX_PATH)
    }

    pub(crate) fn shell_directory(&mut self) -> Result<String, olo_rex_vt::VtError> {
        let report = self.directory_report();
        self.paths.directory = Some(report.clone());
        report
    }

    pub(crate) fn path_revision(&self) -> u64 {
        self.paths.revision
    }

    /// A new prompt may leave the same word at the same cell. Forget the
    /// old hover and pending click before the host answers for that word.
    pub(super) fn check_path_folder(&mut self, cx: &mut Cx<Self>) {
        let Some(was) = &self.paths.directory else { return };
        if self.paths.looked.is_empty() && self.paths.clicked.is_none() {
            self.paths.forget_hover();
        } else if *was != self.directory_report() {
            self.paths.forget();
            self.visual.clear_hover_cache();
            self.find_link(None, cx);
        }
    }

    /// Which paths its text has links for.
    fn finding(&self) -> links::Paths {
        if self.paths.on { links::Paths::Relative } else { links::Paths::Named }
    }

    /// The link under `at` (none: none is looked for), kept for the pane to underline and
    /// its tip shown or put away. Whether it changed. A path is a link only once its host
    /// has said it is there: one not yet asked is asked now.
    fn find_link(&mut self, at: Option<Point<Pixels>>, cx: &mut Cx<Self>) -> bool {
        let Some(metrics) = self.metrics.clone() else { return false };
        let (finding, mut ask) = (self.finding(), None);
        let changed = {
            let drawn = self.drawn.borrow();
            let paths = &self.paths;
            let use_frame = drawn.frame_current && drawn.frame.header.is_some();
            if !use_frame {
                self.visual.clear_hover_cache();
            }
            let stamp = (drawn.frame.owner, drawn.frame.revision);
            let hit = links::hover_at_stamped(&self.visual, &metrics, PADDING, at, stamp, |col, row| {
                let hover = if use_frame {
                    links::link_finding_in_frame(&drawn.frame, &drawn.term, col, row, finding)?
                } else {
                    links::link_finding(&drawn.term, col, row, finding)?
                };
                match path_ask(&hover.target).filter(|_| paths.on) {
                    Some(path) => match paths.looked.get(&path.written) {
                        Some(Some(Ok(Some(_)))) => Some(hover),
                        Some(_) => None,
                        None => {
                            ask = Some(path);
                            None
                        }
                    },
                    None => Some(hover),
                }
            });
            if !use_frame {
                self.visual.clear_hover_cache();
            }
            hit
        };
        if let Some(path) = ask {
            self.paths.looked.insert(path.written.clone(), None);
            cx.emit(TerminalEvent::LookPath(path));
        }
        if changed {
            let tip = self.visual.hover.borrow().as_ref().and_then(|hover| Some((tip_of(hover, self.host_here, self.paths.found(&hover.target))?, links::tip_anchor(hover, &self.visual, &metrics, PADDING))));
            match tip {
                Some((said, anchor)) => olo_kit::tip::hover(cx, TIP, said, anchor, true),
                None => olo_kit::tip::hover(cx, TIP, "", Bounds::default(), false),
            }
            cx.invalidate();
        }
        changed
    }

    /// The pointer moved over the terminal: the link under it is looked for while the key
    /// that opens links is held, and let go otherwise.
    pub(super) fn pointer_moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        self.visual.pointer.set(Some(e.position));
        self.links_held(olo_kit::keys::opens_links(&e.modifiers));
        let at = olo_kit::keys::opens_links(&e.modifiers).then_some(e.position);
        if at.is_some() || self.visual.hover.borrow().is_some() {
            self.find_link(at, cx);
        }
    }

    /// The key that opens links went down or up with the pointer over the terminal.
    pub(super) fn link_key(&mut self, e: &ModifiersChangedEvent, cx: &mut Cx<Self>) {
        self.links_held(olo_kit::keys::opens_links(&e.modifiers));
        let at = self.visual.pointer.get().filter(|_| olo_kit::keys::opens_links(&e.modifiers));
        if at.is_some() || self.visual.hover.borrow().is_some() {
            self.find_link(at, cx);
        }
    }

    /// Whether the key that opens links is held: let go, what the host said of paths is
    /// forgotten (asked again at the next press: a file may come or go meanwhile).
    fn links_held(&mut self, held: bool) {
        if self.paths.held && !held {
            self.paths.forget_hover();
            self.visual.clear_hover_cache();
        }
        self.paths.held = held;
    }

    /// What the host said of the path written `written` ([`TerminalEvent::LookPath`]): a
    /// link now where it is there, and shown where it was clicked meanwhile.
    pub fn path_looked(&mut self, written: &str, look: PathLook, cx: &mut Cx<Self>) {
        if let Some((_, chosen)) = self.paths.clicked.take_if(|(clicked, _)| clicked == written) {
            self.path_chosen(written, &look, chosen, cx);
        }
        if let Some(slot) = self.paths.looked.get_mut(written) {
            *slot = Some(look);
            self.visual.clear_hover_cache();
            let at = self.visual.pointer.get().filter(|_| self.paths.held);
            self.find_link(at, cx);
        }
    }

    /// The path written `written` clicked (or `chosen` in the menu), its host having said
    /// `look`: shown where it is there; where it isn't, nothing for a click and words for
    /// a choice; why it couldn't be asked, said.
    fn path_chosen(&mut self, written: &str, look: &PathLook, chosen: bool, cx: &mut Cx<Self>) {
        match look {
            Ok(Some(found)) => cx.emit(TerminalEvent::OpenPath(found.clone())),
            Ok(None) if chosen => self.show_notice(olo_kit::tr!("{} isn’t on the host.", written), cx),
            Ok(None) => {}
            Err(why) => self.show_notice(why.clone(), cx),
        }
    }

    /// The path under `at` the terminal's text names, if it finds paths.
    fn path_at(&self, at: Point<Pixels>) -> Option<PathAsk> {
        let metrics = self.metrics.as_ref().filter(|_| self.paths.on)?;
        let (col, row) = metrics.cell_at(self.visual.bounds.get(), PADDING, at, self.visual.shift.get());
        let drawn = self.drawn.borrow();
        let hover = if drawn.frame_current && drawn.frame.header.is_some() {
            links::link_finding_in_frame(&drawn.frame, &drawn.term, col, row, self.finding())?
        } else {
            links::link_finding(&drawn.term, col, row, self.finding())?
        };
        path_ask(&hover.target)
    }

    /// A path clicked (`chosen`: in the menu) whose host hasn't said it is there: shown
    /// once it says so, or why not said. Whether the click was one on a path.
    fn path_clicked(&mut self, path: PathAsk, chosen: bool, cx: &mut Cx<Self>) -> bool {
        match self.paths.looked.get(&path.written).cloned() {
            Some(Some(look)) => {
                let was_one = chosen || look.is_err();
                self.path_chosen(&path.written, &look, chosen, cx);
                was_one
            }
            asking => {
                if asking.is_none() {
                    self.paths.looked.insert(path.written.clone(), None);
                    cx.emit(TerminalEvent::LookPath(path.clone()));
                }
                self.paths.clicked = Some((path.written, chosen));
                true
            }
        }
    }

    /// The path the terminal's menu was opened on, if it was opened on one (for its Show
    /// in File Manager).
    pub(super) fn menu_path(&mut self, at: Point<Pixels>) -> bool {
        self.paths.menu = self.path_at(at);
        self.paths.menu.is_some()
    }

    /// Show in File Manager chosen in the terminal's menu.
    pub(super) fn show_menu_path(&mut self, cx: &mut Cx<Self>) {
        if let Some(path) = self.paths.menu.take() {
            self.path_clicked(path, true, cx);
        }
    }

    /// The pointer left the terminal: no link under it.
    pub(super) fn pointer_left(&mut self, over: &bool, cx: &mut Cx<Self>) {
        if !*over {
            self.visual.pointer.set(None);
            if self.visual.hover.borrow().is_some() {
                self.find_link(None, cx);
            }
        }
    }

    /// A click with the key that opens links at `at`: the link there opened, or said why
    /// not. Whether there was one (the click is then nobody else's): a path the host is
    /// still being asked of is one, shown if it says it is there.
    pub(super) fn click_link(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) -> bool {
        self.find_link(Some(at), cx);
        let Some(target) = self.visual.hover.borrow().as_ref().map(|h| h.target.clone()) else {
            return self.path_at(at).is_some_and(|path| self.path_clicked(path, false, cx));
        };
        match verdict(&target, self.host_here, self.paths.found(&target)) {
            Verdict::Show(found) => cx.emit(TerminalEvent::OpenPath(found)),
            Verdict::Open(address) => match self.opener.clone() {
                Some(open) => open(&address, cx),
                None => cx.work(
                    move || olo_xdg::open::open(&olo_xdg::open::Target::Url(address)).err().map(|e| e.to_string()),
                    TermMsg::Opened,
                ),
            },
            Verdict::HostsOwn(address) => self.show_notice(hosts_own_said(&links::tip_address(&address)), cx),
            Verdict::Refused(scheme) => self.show_notice(olo_kit::tr!("Not opened: from a terminal, only web and mail links open (this one is {}).", scheme), cx),
            Verdict::Path(path) => self.show_notice(olo_kit::tr!("{} is a path on the host: it isn’t opened here.", path), cx),
        }
        true
    }

    /// A link the person's computer couldn't open (no program opens it): said.
    pub(super) fn link_not_opened(&mut self, why: String, cx: &mut Cx<Self>) {
        self.show_notice(olo_kit::tr!("Couldn’t open the link: {}", why), cx);
    }

    /// The link under the pointer as it is drawn: the hand over it, and for agents what it
    /// is, where it goes (its name) and what its tip says to the person (its value).
    pub(super) fn paint_link(&self, g: &mut olo_kit::Painter, inner: Bounds<Pixels>) {
        let hover = self.visual.hover.borrow();
        let Some((hover, metrics)) = hover.as_ref().zip(self.metrics.as_ref()) else {
            g.set_cursor_style(CursorStyle::IBeam, inner);
            return;
        };
        g.set_cursor_style(CursorStyle::PointingHand, inner);
        let found = self.paths.found(&hover.target);
        let goes = match verdict(&hover.target, self.host_here, found) {
            Verdict::Open(address) | Verdict::HostsOwn(address) => address,
            Verdict::Show(found) => found.path,
            Verdict::Refused(_) | Verdict::Path(_) => match &hover.target {
                LinkTarget::Url(address) => address.clone(),
                LinkTarget::FilePath { path, .. } => path.clone(),
            },
        };
        let at = style::snap(g, links::tip_anchor(hover, &self.visual, metrics, PADDING));
        let tip = tip_of(hover, self.host_here, found).map(Into::into);
        g.agent(agent::Node { role: "Link", name: Some(goes.into()), value: tip, bounds: at, enabled: true, clickable: true, ..Default::default() });
    }
}
