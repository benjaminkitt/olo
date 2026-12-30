//! One window of a program on another app_server than its others (an
//! agent screen's: `olo-screen take` of one window of Chrome's, whose
//! every window and app is one process on one connection).
//!
//! A Wayland connection is to one compositor, so the window gets a
//! connection of its own there: a second [`Client`] (a *side*) beside the
//! program's (the *main* one), which holds the window's objects (its
//! surface and what was made for it: the xdg_surface, the toplevel,
//! subsurfaces, viewport, fractional scale, decoration) and a copy of
//! what every window needs of the connection (the registry, the bound
//! globals, the seat's devices, regions). It is replayed on that
//! app_server by the machinery a restart uses, and from then on:
//!
//! - **The program's requests** are read once, here (`read_program`), and
//!   handed to the connection that has their object (`dispatch`): a
//!   window's own, to its connection; one every connection has (a region,
//!   a seat), to them all; what is made for a surface, where the surface
//!   is. A buffer is made on a window's connection from its recipe the
//!   first time it is attached there (`bring`). A new surface is the main
//!   connection's until it becomes a popup or a subsurface of a window
//!   elsewhere, when it goes there (`transfer`). They wait while any
//!   connection is being replayed, or until an app_server has said it is
//!   done with what was taken from it (`gate`): one order, everywhere.
//! - **On a side the program's ids are not app_server's** ([`Xlate`]): its
//!   app_server has only that window's objects, given ids from the bottom
//!   as they are made, so nothing the program makes later can collide and
//!   the proxy's own temporary objects have room.
//! - **What the app_servers say** goes to the program through `deliver`,
//!   which makes one seat of several: a pointer or a keyboard is in one
//!   app_server's window at a time as far as the program knows, so when
//!   the other's input comes the program is told a leave and an enter
//!   first, with that keyboard's keymap and modifiers. A side's word on
//!   what is the main connection's to say (globals, the seat's
//!   capabilities, formats, the clipboard's offers) is dropped
//!   (`side_event`).
//! - **Ids end once**: the program is told `delete_id` by the main
//!   connection where it has the object, by the side alone where only it
//!   does.
//!
//! The window comes back the same way (`Client::move_to` on its side,
//! to the proxy's own app_server: a second connection there), or with
//! its app_server's end. When its last surface is destroyed its
//! connection is closed (`reap`), and with no window elsewhere the
//! program is one connection again, read as ever.
//!
//! Not carried to a window elsewhere: popups open at the move (dismissed,
//! as at a restart), text input (an input method; keys are), the
//! clipboard's and a drag's offers from that app_server (what the program
//! copies while typed into there is that display's selection), a cursor
//! drawn by the program (its named cursors are).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_backend::protocol::{ArgumentType, Interface, MessageDesc};

use super::{BufferId, Client, Extra, Obj, Phase, Rects, Res, Temp};
use crate::interfaces::{self as ifs, event, request};
use crate::wire::{Arg, Conn, Msg, SERVER_START, decode};

/// A side's temporary objects (a recipe's pool, a region made to commit
/// contents) have the program's ids from here: no program counts so far.
const TEMPS: u32 = 0xfe00_0000;

/// Issued activation tokens are accepted by app_server for ten seconds.
const LAUNCH_LIFETIME: Duration = Duration::from_secs(10);
const MAX_LAUNCHES: usize = 16;

struct Launch {
    token: Vec<u8>,
    to: Option<PathBuf>,
    after: u64,
    expires: Instant,
    /// An explicit launch reserves its token for a new toplevel.
    new_window: bool,
}

enum LaunchRoute {
    Here,
    Identified,
    Replaying,
    Discard,
}

#[derive(Clone, Copy)]
struct LaunchInput {
    serial: u32,
    key: usize,
    surface: u32,
    after: u64,
    expires: Instant,
}

/// What makes a connection a window's own.
pub(super) struct Side {
    /// Which of the program's connections it is (the main one is 0),
    /// kept as others come and go.
    key: usize,
    /// Protocol errors its app_servers have answered it with.
    errors: u8,
    /// Upstream `wl_surface` ids already in use on this side's destination
    /// app_server by the main connection or another side: skipped when
    /// allocating a surface's upstream id so `(pid, surface)` stays unique.
    avoid: HashSet<u32>,
}

impl Side {
    /// Where the program's ids for this app_server's own objects begin.
    pub(super) fn server_ids(&self) -> u32 {
        0xff80_0000 + ((self.key as u32 & 0x3f) << 16)
    }
}

/// The program's ids for its objects, and a side's app_server's.
pub(super) struct Xlate {
    up: HashMap<u32, u32>,
    down: HashMap<u32, u32>,
    /// Ids app_server has freed, to give again (it takes a new id only
    /// up to one past the highest yet).
    free: BTreeSet<u32>,
    next: u32,
}

impl Xlate {
    fn new() -> Xlate {
        Xlate { up: HashMap::new(), down: HashMap::new(), free: BTreeSet::new(), next: 2 }
    }

    /// A new app_server: nothing is there yet.
    pub(super) fn reset(&mut self) {
        *self = Xlate::new();
    }

    fn make(&mut self, id: u32) -> u32 {
        if let Some(up) = self.up.get(&id) {
            return *up;
        }
        let up = self.free.pop_first().unwrap_or_else(|| {
            self.next += 1;
            self.next - 1
        });
        self.up.insert(id, up);
        self.down.insert(up, id);
        up
    }

    /// A request made app_server's: its object and the ones it names by
    /// app_server's ids, the one it makes given one. False if its object
    /// isn't there.
    pub(super) fn outgoing(&mut self, msg: &mut Msg) -> bool {
        let ours = |id: u32| id > 1 && id < SERVER_START;
        if ours(msg.id) {
            match self.up.get(&msg.id) {
                Some(up) => msg.id = *up,
                None => return false,
            }
        }
        for a in &mut msg.args {
            match a {
                Arg::NewId(n) if ours(*n) => *n = self.make(*n),
                Arg::Object(o) if ours(*o) => *o = self.up.get(o).copied().unwrap_or(0),
                _ => {}
            }
        }
        true
    }

    /// The next upstream id `make` would allocate.
    fn peek_next(&self) -> u32 {
        self.free.first().copied().unwrap_or(self.next)
    }

    /// app_server's id for the program's.
    fn up_id(&self, id: u32) -> Option<u32> {
        self.up.get(&id).copied()
    }

    /// The program's id for app_server's.
    pub(super) fn down(&self, up: u32) -> Option<u32> {
        self.down.get(&up).copied()
    }

    /// app_server freed `up`: the program's id it was, if it still was
    /// one.
    pub(super) fn freed(&mut self, up: u32) -> Option<u32> {
        self.free.insert(up);
        let id = self.down.remove(&up)?;
        self.up.remove(&id);
        Some(id)
    }

    /// The program's `id` is no more; app_server's id for it stays taken
    /// until it frees it.
    pub(super) fn retire(&mut self, id: u32) -> Option<u32> {
        let up = self.up.remove(&id)?;
        self.down.remove(&up);
        Some(up)
    }
}

/// Where an app_server has a pointer or a keyboard: in which surface,
/// by which enter, and where in it.
struct At {
    serial: u32,
    surface: u32,
    x: i32,
    y: i32,
}

/// The program's side of several connections: its requests waiting to be
/// handed out, and its one seat.
#[derive(Default)]
pub(super) struct Shared {
    inbox: VecDeque<Msg>,
    /// What each of the program's objects is, to read its requests by,
    /// whichever connection has it.
    kinds: HashMap<u32, (&'static Interface, u32)>,
    keys: usize,
    /// Pointer or keyboard → the connection whose input the program has.
    owner: HashMap<u32, usize>,
    /// `(connection, pointer)` whose forwarded `leave` still awaits its
    /// matching `wl_pointer.frame` (since `leave` cleared `owner`).
    leave_frame: HashSet<(usize, u32)>,
    /// (Connection, device) → where its app_server has the device.
    at: HashMap<(usize, u32), At>,
    keymap: HashMap<(usize, u32), Msg>,
    modifiers: HashMap<(usize, u32), Msg>,
    repeat: HashMap<(usize, u32), Msg>,
    /// Keyboard → the connection whose keymap the program has.
    shown: HashMap<u32, usize>,
    /// Pings waiting for the program's pong: (serial, connection).
    pings: VecDeque<(u32, usize)>,
    /// Launch origins for the exact new toplevel named in activate.
    launches: VecDeque<Launch>,
    /// Input the application can name in an xdg activation request.
    launch_input: VecDeque<LaunchInput>,
    /// Token creation waits for its setters, which name the launcher.
    token_requests: HashMap<u32, Vec<Msg>>,
    /// A token request handed to the compositor where its input occurred.
    token_origins: HashMap<u32, LaunchInput>,
    /// Buffers waiting for an activation to name the compositor and
    /// workspace. Requests on other windows keep moving; those on a buffer
    /// or a region a waiting request names wait behind it (`dispatch`).
    /// One queue, in the program's order: windows can share a region.
    awaiting_picture: VecDeque<Msg>,
    /// The surfaces with requests there.
    awaiting_surfaces: HashSet<u32>,
    /// Every object the requests in `awaiting_picture` name.
    awaiting_names: HashSet<u32>,
    /// Edits a later setter must see even if an earlier setter still waits.
    region_edits: HashMap<u32, Rects>,
    pictured_launches: HashSet<u32>,
}

/// Interfaces every connection of a program has an object of: what any
/// window needs beside its own surface. A request on one goes to them
/// all (but for what `choose` sends to one).
pub(super) fn shared(iface: &str) -> bool {
    matches!(
        iface,
        "wl_display"
            | "wl_registry"
            | "wl_fixes"
            | "wl_compositor"
            | "wl_subcompositor"
            | "wl_region"
            | "wl_shm"
            | "zwp_linux_dmabuf_v1"
            | "xdg_wm_base"
            | "xdg_activation_v1"
            | "xdg_positioner"
            | "xdg_wm_dialog_v1"
            | "zxdg_decoration_manager_v1"
            | "org_kde_kwin_server_decoration_manager"
            | "wl_seat"
            | "wl_pointer"
            | "wl_keyboard"
            | "wl_touch"
            | "wl_data_device_manager"
            | "wl_data_device"
            | "wl_data_source"
            | "wp_viewporter"
            | "wp_fractional_scale_manager_v1"
            | "wp_cursor_shape_manager_v1"
            | "wp_cursor_shape_device_v1"
            | "wp_presentation"
            | "wp_single_pixel_buffer_manager_v1"
            | "wp_alpha_modifier_v1"
            | "wp_content_type_manager_v1"
            | "zwp_idle_inhibit_manager_v1"
            | super::SHORTCUT_MANAGER
            | "wp_fifo_manager_v1"
            | "wp_commit_timing_manager_v1"
    )
}

/// Of those, what a new side is given the program's as it is now: not
/// what can't be made again as it was (a positioner's and a source's
/// setters aren't kept; both are made for one use, and the next one is
/// made everywhere).
fn seeded(iface: &str) -> bool {
    shared(iface) && !matches!(iface, "wl_display" | "xdg_positioner" | "wl_data_source")
}

/// What the program waits on that ends when its surface goes elsewhere,
/// as at a restart.
fn transient(iface: &str) -> bool {
    matches!(iface, "wl_callback" | "wp_presentation_feedback")
}

fn ours(id: u32) -> bool {
    id > 1 && id < SERVER_START
}

fn delete_id(id: u32) -> Msg {
    Msg::new(1, event(ifs::display(), "delete_id"), vec![Arg::Uint(id)])
}

impl Obj {
    /// A copy for another connection, descriptors duplicated.
    fn dup(&self) -> std::io::Result<Obj> {
        let mut slots = Vec::with_capacity(self.slots.len());
        for (slot, m, a, b) in &self.slots {
            slots.push((*slot, m.dup()?, *a, *b));
        }
        let msgs = |list: &[Msg]| list.iter().map(Msg::dup).collect::<std::io::Result<Vec<Msg>>>();
        let x = match &self.x {
            Extra::None => Extra::None,
            Extra::Surface(s) => Extra::Surface(s.clone()),
            Extra::Buffer { recipe, busy, via } => Extra::Buffer { recipe: msgs(recipe)?, busy: *busy, via: *via },
            Extra::Pool { size } => Extra::Pool { size: *size },
            Extra::Params { adds, used } => Extra::Params { adds: msgs(adds)?, used: *used },
            Extra::Region(r) => Extra::Region(r.clone()),
            Extra::Touch { .. } => Extra::Touch { contacts: HashSet::new(), frame: false },
            Extra::XdgSurface { surface, role } => Extra::XdgSurface { surface: *surface, role: *role },
            Extra::Popup { xdg } => Extra::Popup { xdg: *xdg },
            Extra::Toplevel { xdg } => Extra::Toplevel { xdg: *xdg },
            Extra::Layer { surface } => Extra::Layer { surface: *surface },
            Extra::Subsurface { surface, parent } => Extra::Subsurface { surface: *surface, parent: *parent },
            Extra::PointerShape { seat } => Extra::PointerShape { seat: *seat },
            Extra::ShortcutInhibitor { seat, .. } => Extra::ShortcutInhibitor { seat: *seat, active: false },
            Extra::Token { done } => Extra::Token { done: *done },
        };
        Ok(Obj {
            iface: self.iface,
            version: self.version,
            seq: self.seq,
            create: self.create.as_ref().map(Msg::dup).transpose()?,
            parent: self.parent,
            global: self.global,
            unsent: self.unsent,
            zombie: self.zombie,
            waiting: None,
            destroyed: self.destroyed,
            left: false,
            slots,
            x,
        })
    }
}

impl Client {
    // ---- which connection has what -----------------------------------------

    /// The program's requests are handed out among its connections here,
    /// rather than read by its one connection.
    pub(super) fn split_up(&self) -> bool {
        self.outbox.is_some() && self.side.is_none()
    }

    fn key(&self) -> usize {
        self.side.as_ref().map_or(0, |s| s.key)
    }

    /// Connection `i`: 0 the main one, then the sides.
    fn part(&self, i: usize) -> &Client {
        if i == 0 { self } else { &self.sides[i - 1] }
    }

    fn part_mut(&mut self, i: usize) -> &mut Client {
        if i == 0 { self } else { &mut self.sides[i - 1] }
    }

    /// The connection with this key, the main one if it has gone.
    fn index(&self, key: usize) -> usize {
        self.sides.iter().position(|s| s.key() == key).map_or(0, |i| i + 1)
    }

    fn has(&self, id: u32) -> bool {
        self.objs.get(&id).is_some_and(|o| !o.left)
    }

    fn holders(&self, id: u32) -> Vec<usize> {
        (0..=self.sides.len()).filter(|&i| self.part(i).has(id)).collect()
    }

    /// The surface an object was made for, if for one: itself, the one
    /// it was made on or its making names (a subsurface's own, not its
    /// parent's), or that of what it was made on or names (a toplevel's
    /// xdg_surface's, a decoration's toplevel's).
    fn made_for(&self, id: u32) -> Option<u32> {
        let o = self.objs.get(&id)?;
        if o.iface.name == "wl_surface" {
            return Some(id);
        }
        let (create, parent) = (o.create.as_ref()?, o.parent?);
        // (As it was then: an id since given to something else isn't it.)
        let then = |i: u32| self.objs.get(&i).filter(|p| p.seq < o.seq && !p.destroyed);
        if parent.iface.name == "wl_surface" {
            return then(parent.id).map(|_| parent.id);
        }
        let desc = parent.iface.requests.get(create.op as usize)?;
        let mut named = None;
        for (i, t) in desc.signature.iter().enumerate() {
            if !matches!(t, ArgumentType::Object(_)) {
                continue;
            }
            let Some(p) = then(create.uint(i)) else { continue };
            if p.iface.name == "wl_surface" {
                return Some(create.uint(i));
            }
            if named.is_none() && !shared(p.iface.name) {
                named = Some(create.uint(i));
            }
        }
        if !shared(parent.iface.name) && then(parent.id).is_some() {
            return self.made_for(parent.id);
        }
        named.and_then(|n| self.made_for(n))
    }

    /// The surface `surface` is a subsurface under, or itself.
    fn root(&self, mut surface: u32) -> u32 {
        for _ in 0..64 {
            let parent = match self.objs.get(&surface).map(|o| &o.x) {
                Some(Extra::Surface(s)) => s.sub.and_then(|sub| match self.objs.get(&sub).map(|o| &o.x) {
                    Some(Extra::Subsurface { parent, .. }) => Some(*parent),
                    _ => None,
                }),
                _ => None,
            };
            match parent {
                Some(p) => surface = p,
                None => break,
            }
        }
        surface
    }

    /// `surface`'s tree and everything made for it, in the order made.
    fn family(&self, surface: u32) -> Vec<u32> {
        let root = self.root(surface);
        let mut ids: Vec<(u64, u32)> = self
            .objs
            .iter()
            .filter(|(id, o)| ours(**id) && !o.destroyed && !o.left && !o.unsent && !shared(o.iface.name))
            .filter(|(id, _)| self.made_for(**id).is_some_and(|s| self.root(s) == root))
            .map(|(id, o)| (o.seq, *id))
            .collect();
        ids.sort_unstable();
        ids.into_iter().map(|(_, id)| id).collect()
    }

    /// The popups open over `family`'s surfaces (and over those popups),
    /// each with its xdg_surface, the newest first.
    fn popups_over(&self, family: &[u32]) -> Vec<(u32, u32)> {
        let mut under: HashSet<u32> = family.iter().copied().collect();
        let mut found: Vec<(u64, u32, u32)> = Vec::new();
        loop {
            let more: Vec<(u64, u32, u32)> = self
                .objs
                .iter()
                .filter(|(id, o)| o.iface.name == "xdg_popup" && o.live() && !found.iter().any(|f| f.1 == **id))
                .filter_map(|(id, o)| match o.x {
                    Extra::Popup { xdg } if o.create.as_ref().is_some_and(|c| under.contains(&c.uint(1))) => Some((o.seq, *id, xdg)),
                    _ => None,
                })
                .collect();
            if more.is_empty() {
                break;
            }
            under.extend(more.iter().map(|m| m.2));
            found.extend(more);
        }
        found.sort_unstable_by_key(|f| std::cmp::Reverse(f.0));
        found.into_iter().map(|(_, popup, xdg)| (popup, xdg)).collect()
    }

    // ---- a window to an app_server of its own ------------------------------

    /// Everything can take the program's next request: every connection
    /// live, and no app_server still to say it is done with what was
    /// taken from it.
    fn ready(&self) -> bool {
        self.phase == Phase::Live && self.gates == 0 && self.sides.iter().all(|s| s.phase == Phase::Live && s.gates == 0)
    }

    /// Reserve an origin for this program's next use of this token. Keep
    /// it through replays and enable the same dispatch even on one
    /// connection, which may have been moved away as a whole.
    pub fn register_launch(&mut self, token: Vec<u8>, to: Option<PathBuf>) -> Res {
        if !self.ready() || self.errored {
            return Err("the browser connection is still being replayed".into());
        }
        self.begin_shared_dispatch();
        self.shared.launches.retain(|launch| launch.expires > Instant::now());
        if self.shared.launches.len() >= MAX_LAUNCHES || self.shared.launches.iter().any(|launch| launch.token == token) {
            return Err("too many launch tokens, or this token is already registered".into());
        }
        self.shared.launches.push_back(Launch { token, to, after: self.seq, expires: Instant::now() + LAUNCH_LIFETIME, new_window: true });
        Ok(())
    }

    fn begin_shared_dispatch(&mut self) {
        if self.outbox.is_some() {
            return;
        }
        self.outbox = Some(Vec::new());
        self.shared.kinds = self.objs.iter().map(|(id, o)| (*id, (o.iface, o.version))).collect();
        for ((dev, op), m) in &self.seen {
            let Some(o) = self.objs.get(dev) else { continue };
            let Ok(copy) = m.dup() else { continue };
            match o.iface.events.get(*op as usize).map_or("", |d| d.name) {
                "enter" => {
                    let pointer = o.iface.name == "wl_pointer";
                    self.shared.at.insert((0, *dev), At { serial: m.uint(0), surface: m.uint(1), x: if pointer { m.int(2) } else { 0 }, y: if pointer { m.int(3) } else { 0 } });
                    self.shared.owner.insert(*dev, 0);
                }
                "keymap" => {
                    self.shared.keymap.insert((0, *dev), copy);
                    self.shared.shown.insert(*dev, 0);
                }
                "repeat_info" => {
                    self.shared.repeat.insert((0, *dev), copy);
                }
                "modifiers" => {
                    self.shared.modifiers.insert((0, *dev), copy);
                }
                _ => {}
            }
        }
    }

    /// A split copies both the current picture and any pending attachment.
    fn attached_buffers(&self, ids: &[u32]) -> impl Iterator<Item = BufferId> {
        ids.iter()
            .filter_map(move |id| match &self.objs.get(id)?.x {
                Extra::Surface(s) => Some(s),
                _ => None,
            })
            .flat_map(|s| s.current.buffer().into_iter().chain(s.pending.buffer()))
    }

    /// Give the window whose surface is `surface` a connection of its
    /// own, to the app_server at `to` (its socket for proxied programs;
    /// None, the proxy's own). Its other windows stay as they are.
    pub fn split(&mut self, surface: u32, to: Option<PathBuf>) -> Res {
        if self.side.is_some() {
            return Err("it is one window already".into());
        }
        if self.errored {
            return Err("its connection is ending".into());
        }
        if self.phase != Phase::Live || !self.queue.is_empty() {
            return Err("it is being replayed; try again in a moment".into());
        }
        let window = match self.objs.get(&surface) {
            Some(o) if o.live() => match &o.x {
                Extra::Surface(s) => s.xdg.and_then(|x| self.role(x)).is_some_and(|r| self.objs[&r].iface.name == "xdg_toplevel"),
                _ => false,
            },
            _ => false,
        };
        if !window {
            return Err(format!("it has no window whose surface is {surface}"));
        }
        let family = self.family(surface);
        let popups = self.popups_over(&family);
        // What its surfaces show goes with it, to be shown there at once.
        let shown: HashSet<_> = self.attached_buffers(&family).collect();
        self.shared.keys += 1;
        let mut side = Client::new(Conn::none(), self.pid, self.uid);
        side.side = Some(Side { key: self.shared.keys, errors: 0, avoid: HashSet::new() });
        side.xlate = Some(Xlate::new());
        side.outbox = Some(Vec::new());
        side.next_temp = TEMPS;
        side.away = to;
        // (Any but 0: replayed on its first app_server, not passed through.)
        side.old_server = -1;
        side.seq = self.seq;
        side.max_id = self.max_id;
        side.started = self.started;
        side.globals = self.globals.iter().filter(|g| g.up.is_some()).cloned().collect();
        for (id, o) in &self.objs {
            let goes = family.contains(id) && !transient(o.iface.name);
            let copy = seeded(o.iface.name) || shown.contains(&BufferId { id: *id, seq: o.seq });
            if ours(*id) && !o.left && !o.destroyed && !o.unsent && (goes || (copy && !o.zombie)) {
                let mut obj = o.dup().map_err(|e| format!("its descriptors couldn't be copied: {e}"))?;
                if let Extra::Buffer { busy, .. } = &mut obj.x {
                    *busy = false;
                }
                side.objs.insert(*id, obj);
            }
        }
        side.told = self.told.iter().filter(|((id, _), _)| family.contains(id)).map(|(k, v)| (*k, *v)).collect();
        // From here the program has several connections: what each of
        // its objects is, and its seat as it has it (where the main
        // connection's app_server has its pointers and keyboards, and its
        // keys as that one reads them).
        self.begin_shared_dispatch();
        // Its popups are done, as at a restart: gone from this app_server
        // (the topmost first), the program's to destroy.
        for &(popup, xdg) in &popups {
            for id in [popup, xdg] {
                if let Some(o) = self.objs.get_mut(&id) {
                    let op = request(o.iface, "destroy");
                    o.left = true;
                    self.send_up(Msg::new(id, op, vec![]));
                }
            }
            self.zombify(popup);
        }
        self.split_used = true;
        self.take_out(&family);
        self.sides.push(side);
        let idx = self.sides.len() - 1;
        self.refresh_avoid(idx);
        Ok(())
    }

    /// Record the upstream `wl_surface` ids already in use on side `i`'s
    /// destination app_server (by the main connection or another side) so
    /// side `i` does not reuse one when it replays its window there.
    pub fn refresh_avoid(&mut self, i: usize) {
        let same_away = |a: &Option<PathBuf>, b: &Option<PathBuf>| match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b || std::fs::canonicalize(a).ok().zip(std::fs::canonicalize(b).ok()).is_some_and(|(a, b)| a == b),
            _ => false,
        };
        let to = self.sides[i].away.clone();
        let mut avoid = HashSet::new();
        if same_away(&self.away, &to) {
            for (&id, o) in &self.objs {
                if o.live() && o.iface.name == "wl_surface" {
                    avoid.insert(id);
                }
            }
        }
        for (j, other) in self.sides.iter().enumerate() {
            if j == i || !same_away(&other.away, &to) {
                continue;
            }
            let Some(x) = &other.xlate else { continue };
            for (&id, o) in &other.objs {
                if o.live()
                    && o.iface.name == "wl_surface"
                    && let Some(up) = x.up_id(id)
                {
                    avoid.insert(up);
                }
            }
        }
        if let Some(side) = self.sides[i].side.as_mut() {
            side.avoid = avoid;
        }
    }

    /// Before creating a `wl_surface` on a side, burn a temporary sync if
    /// the next upstream id is already used by another connection's surface
    /// of this program on the same app_server.
    pub(super) fn dodge_surface_id(&mut self) {
        loop {
            let clash = match (&self.side, &self.xlate) {
                (Some(s), Some(x)) => s.avoid.contains(&x.peek_next()),
                _ => false,
            };
            if !clash {
                break;
            }
            let t = self.temp(Self::callback_iface(), Temp::Filler);
            self.send_up(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(t)]));
        }
    }

    /// `ids` (a surface's family, in the order made) are another
    /// connection's from here: destroyed on this app_server, the newest
    /// first (a role before its xdg_surface before its surface), and
    /// forgotten when it has said so (`gate`). The program is told what
    /// that ends here: its input in them leaves, its frame callbacks
    /// fire, and its capture of the keyboard ends.
    fn take_out(&mut self, ids: &[u32]) {
        let focus: Vec<(u32, u32)> = self.focus.iter().filter(|(_, s)| ids.contains(s)).map(|(d, s)| (*d, *s)).collect();
        for (dev, surface) in focus {
            self.focus.remove(&dev);
            let Some(o) = self.objs.get(&dev) else { continue };
            let (iface, version) = (o.iface, o.version);
            if matches!(iface.name, "wl_pointer" | "wl_keyboard") {
                self.seen.remove(&(dev, event(iface, "enter")));
            }
            match iface.name {
                "wl_pointer" => {
                    self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(surface)]));
                    if version >= 5 {
                        self.send_down(Msg::new(dev, event(iface, "frame"), vec![]));
                    }
                }
                "wl_keyboard" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(surface)])),
                "zwp_text_input_v3" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Object(surface)])),
                "wl_data_device" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![])),
                _ => {}
            }
        }
        let time = self.started.elapsed().as_millis() as u32;
        for &id in ids.iter().rev() {
            let Some(o) = self.objs.get_mut(&id) else { continue };
            let (iface, version, absent) = (o.iface, o.version, o.zombie || o.waiting.is_some());
            if let Some(msg) = o.end_inhibition(id) {
                self.send_down(msg);
            }
            self.unlink(id);
            self.held.remove(&id);
            if absent {
                // Never on this app_server: the other connection answers
                // for it now.
                self.objs.remove(&id);
                continue;
            }
            // What the program waits on there ends, as at a restart. (Its
            // id ends only if this app_server frees it, `event`: one that
            // keeps a callback whose surface went keeps the id, and told
            // of its end here the program would use it again.)
            let waited = match iface.name {
                "wl_callback" => Some(Msg::new(id, event(iface, "done"), vec![Arg::Uint(time)])),
                "wp_presentation_feedback" => Some(Msg::new(id, event(iface, "discarded"), vec![])),
                _ => None,
            };
            let ended = waited.is_some();
            match waited {
                Some(m) => self.send_down(m),
                None => {
                    if let Some(op) = iface.requests.iter().position(|d| d.is_destructor && d.signature.is_empty() && d.since <= version) {
                        self.send_up(Msg::new(id, op as u16, vec![]));
                    }
                }
            }
            if let Some(o) = self.objs.get_mut(&id) {
                o.left = true;
                o.destroyed = ended;
                o.slots.clear();
                o.create = None;
            }
        }
        self.told.retain(|(id, _), _| !ids.contains(id));
        self.acked.retain(|(o, _)| !ids.contains(o));
        self.sent_configures.retain(|(o, _)| !ids.contains(o));
        self.pending_toplevel_states.retain(|o, _| !ids.contains(o));
        self.sent_toplevel_states.retain(|(o, _), _| !ids.contains(o));
        self.gate();
    }

    /// Ask app_server to say when it has done everything so far (the
    /// destroys of what was taken from it, and their delete_ids): the
    /// program's requests wait for that, so an id it frees and uses again
    /// is never still something else here. The barrier is one past the
    /// highest client id sent on this connection: nothing of the program's
    /// is sent until it is back.
    fn gate(&mut self) {
        let id = if self.xlate.is_some() {
            self.temp(Self::callback_iface(), Temp::Gate)
        } else {
            let id = self.highest_up + 1;
            self.temps.insert(id, (Self::callback_iface(), Temp::Gate));
            id
        };
        self.send_up(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(id)]));
        self.gates += 1;
    }

    /// The barrier is back (its id freed): what was taken is gone here.
    pub(super) fn gate_done(&mut self) {
        self.gates = self.gates.saturating_sub(1);
        if self.gates == 0 {
            // Keep `o.left && o.destroyed` (pending wl_callback or
            // wp_presentation_feedback that app_server hasn't fired yet)
            // until app_server frees the id with delete_id, so late events
            // on it are decoded and dropped rather than ending the program.
            self.objs.retain(|_, o| !o.left || o.zombie || o.destroyed);
            for o in self.objs.values_mut() {
                if !o.destroyed {
                    o.left = false;
                }
            }
        }
    }

    /// A surface's family (`ids`, in the main connection, in the order
    /// made) to side `to`, made there as it is here: a new surface that
    /// is becoming a popup or a subsurface of a window there.
    fn transfer(&mut self, ids: &[u32], to: usize) -> bool {
        if to == 0 || ids.is_empty() {
            return false;
        }
        let mut copies = Vec::new();
        for &id in ids {
            let Some(o) = self.objs.get(&id) else { continue };
            if transient(o.iface.name) {
                continue;
            }
            match o.dup() {
                Ok(c) => copies.push((id, c)),
                Err(_) => return false,
            }
        }
        let told: Vec<((u32, u16), u32)> = self.told.iter().filter(|((id, _), _)| ids.contains(id)).map(|(k, v)| (*k, *v)).collect();
        let side = &mut self.sides[to - 1];
        side.told.extend(told);
        let mut made = Vec::new();
        for (id, c) in copies {
            if !c.zombie {
                made.push(id);
            }
            side.objs.insert(id, c);
        }
        for &id in &made {
            side.replay_create(id);
        }
        for &id in &made {
            side.replay_setters(id);
        }
        // Bring any buffer already attached to a transferred surface before
        // committing its contents on `to`.
        let attached: Vec<_> = self.attached_buffers(ids).collect();
        for b in attached {
            if self.buffer_id(b.id) == Some(b) && !self.part(to).has(b.id) {
                self.bring(b.id, to);
            }
        }
        let side = &mut self.sides[to - 1];
        // (One committed before it had its place: its contents again.)
        let compositor = side.objs.iter().find(|(_, o)| o.iface.name == "wl_compositor" && o.live()).map(|(id, o)| (*id, o.iface));
        let mut done = HashSet::new();
        for &id in &made {
            if matches!(side.objs.get(&id).map(|o| &o.x), Some(Extra::Surface(s)) if s.sub.is_none()) {
                side.commit_tree(id, compositor, &mut done);
            }
        }
        self.take_out(ids);
        true
    }

    /// Buffer `id` on side `to`, made from its recipe: it is being
    /// attached to a surface there. False if it can't be.
    fn bring(&mut self, id: u32, to: usize) -> bool {
        let copy = match self.objs.get(&id) {
            Some(o) if o.live() && matches!(&o.x, Extra::Buffer { recipe, .. } if !recipe.is_empty()) => o.dup(),
            _ => return false,
        };
        let Ok(mut copy) = copy else { return false };
        if let Extra::Buffer { busy, .. } = &mut copy.x {
            *busy = false;
        }
        let side = &mut self.sides[to - 1];
        side.objs.insert(id, copy);
        side.replay_create(id);
        if side.objs.get(&id).is_some_and(|o| o.live()) {
            return true;
        }
        side.objs.remove(&id);
        false
    }

    // ---- the program's requests --------------------------------------------

    /// Read the program's requests and hand them out.
    pub(super) fn read_program(&mut self) -> Res {
        while let Some((id, op, len)) = self.down.peek()? {
            let body = self.down.inbuf[8..len].to_vec();
            self.down.inbuf.drain(..len);
            let Some(&(iface, version)) = self.shared.kinds.get(&id) else {
                return Err(format!("request to unknown object {id}"));
            };
            let desc = iface.requests.get(op as usize).ok_or_else(|| format!("{}: no request {op}", iface.name))?;
            let msg = decode(id, op, &body, desc.signature, &mut self.down.infds)?;
            if let Some(new) = msg.new_id() {
                let (child, version) = if iface.name == "wl_registry" {
                    let child = ifs::global(msg.str(1)).ok_or_else(|| format!("bind to {}", String::from_utf8_lossy(msg.str(1))))?;
                    (child, msg.uint(2))
                } else {
                    (desc.child_interface.ok_or("untyped new id")?, version)
                };
                if new >= SERVER_START || new == 0 {
                    return Err(format!("bad new id {new}"));
                }
                self.shared.kinds.insert(new, (child, version));
            }
            self.shared.inbox.push_back(msg);
            if self.shared.inbox.len() > 200_000 {
                return Err("too many requests waiting".into());
            }
        }
        self.settle();
        Ok(())
    }

    /// Requests of the program's waiting to be handed out.
    pub fn held_back(&self) -> usize {
        self.shared.inbox.len() + self.shared.awaiting_picture.len()
    }

    /// Time until a launch expires while a buffer is waiting.
    pub fn launch_timeout(&self) -> Option<Duration> {
        if self.shared.awaiting_picture.is_empty() || !self.ready() {
            return None;
        }
        // A launch can expire between the last check and going to sleep.
        // Another token issued after that window opened cannot claim it.
        if self.shared.awaiting_surfaces.iter().any(|&s| !self.could_launch_elsewhere(s)) {
            return Some(Duration::ZERO);
        }
        self.shared.launches.iter().map(|launch| launch.expires.saturating_duration_since(Instant::now())).min()
    }

    /// Say what the app_servers said, hand out what the program asked
    /// (while everything can take it), close the connections of windows
    /// that are no more, and with none left be one connection again.
    /// After anything was read; nothing to do for a program with one
    /// connection.
    pub fn settle(&mut self) {
        if !self.split_up() {
            return;
        }
        loop {
            self.deliver();
            self.reap();
            if !self.ready() {
                break;
            }
            if !self.shared.awaiting_picture.is_empty() {
                let ready: Vec<_> = self.shared.awaiting_surfaces.iter().copied().filter(|s| !self.could_launch_elsewhere(*s)).collect();
                for surface in ready {
                    self.unhold_picture(surface);
                }
            }
            let Some(msg) = self.shared.inbox.pop_front() else { break };
            self.dispatch(msg);
        }
        self.shared.launches.retain(|launch| launch.expires > Instant::now());
        if self.shared.launches.is_empty() {
            self.shared.pictured_launches.clear();
        }
        if self.sides.is_empty() && self.gates == 0 && self.shared.launches.is_empty() && self.shared.awaiting_picture.is_empty() {
            // (The main connection keeps what waits itself, replaying or
            // not.)
            while let Some(msg) = self.shared.inbox.pop_front() {
                let child = msg.new_id().and_then(|n| self.shared.kinds.get(&n).copied());
                self.accept(msg, child, None);
            }
            self.deliver();
            self.outbox = None;
            self.shared = Shared::default();
        }
    }

    /// A request handed to this connection: what it makes noted, then
    /// passed on as ever.
    fn accept(&mut self, msg: Msg, child: Option<(&'static Interface, u32)>, seq: Option<u64>) {
        if let (Some(new), Some((child, version))) = (msg.new_id(), child) {
            self.max_id = self.max_id.max(new);
            // (One count for all of a program's connections, so what was
            // made before what reads the same on each.)
            self.seq = seq.unwrap_or(self.seq + 1);
            self.objs.insert(new, Obj::new(child, version, self.seq));
            self.told.retain(|&(id, _), _| id != new);
        }
        self.queue.push_back(msg);
        self.pump();
    }

    fn dispatch(&mut self, msg: Msg) {
        let Some(&(iface, _)) = self.shared.kinds.get(&msg.id) else { return };
        let Some(desc) = iface.requests.get(msg.op as usize) else { return };
        if (iface.name, desc.name) == ("xdg_activation_v1", "get_activation_token")
            && !self.sides.is_empty()
            && self.shared.token_requests.len() < MAX_LAUNCHES
            && let Some(id) = msg.new_id()
        {
            self.shared.token_requests.insert(id, vec![msg]);
            return;
        }
        if iface.name == "xdg_activation_token_v1" && self.shared.token_requests.contains_key(&msg.id) {
            self.request_launch_token(msg, desc.name);
            return;
        }
        if (iface.name, desc.name) == ("xdg_activation_v1", "activate") {
            match self.route_launch(&msg) {
                LaunchRoute::Here => {}
                LaunchRoute::Identified => self.unhold_picture(msg.uint(1)),
                LaunchRoute::Replaying => {
                    // The side gets its own configure as it replays the empty
                    // surface. The activation leads its first buffer.
                    self.unhold_picture(msg.uint(1));
                    self.shared.inbox.push_front(msg);
                    return;
                }
                LaunchRoute::Discard => return,
            }
        }
        // Closing normally starts with the toplevel. Once its role goes
        // away, settle would otherwise commit an abandoned first picture.
        if desc.is_destructor
            && !self.shared.awaiting_surfaces.is_empty()
            && matches!(iface.name, "xdg_toplevel" | "xdg_surface" | "wl_surface")
            && let Some(surface) = self.made_for(msg.id)
            && self.shared.awaiting_surfaces.contains(&surface)
        {
            let commit = request(self.shared.kinds[&surface].0, "commit");
            self.shared.awaiting_picture.retain(|m| m.id != surface || m.op != commit);
            self.shared.inbox.push_front(msg);
            self.unhold_picture(surface);
            return;
        }
        if iface.name == "wl_surface" {
            if desc.is_destructor {
                // Switching connections synthesizes a leave for the old
                // focus. Forget it before the program can reuse this id.
                self.shared.at.retain(|(key, dev), at| {
                    if at.surface != msg.id {
                        return true;
                    }
                    if self.shared.owner.get(dev) == Some(key) {
                        self.shared.owner.remove(dev);
                    }
                    false
                });
                self.shared.pictured_launches.remove(&msg.id);
            } else if self.shared.awaiting_surfaces.contains(&msg.id) || (desc.name == "attach" && msg.uint(0) != 0 && self.could_launch_elsewhere(msg.id)) {
                self.shared.awaiting_surfaces.insert(msg.id);
                self.hold(msg);
                return;
            }
        } else if matches!(iface.name, "wl_buffer" | "wl_region") && self.shared.awaiting_names.contains(&msg.id) {
            // A waiting request names this buffer or region: destroyed now,
            // its id could be another object's by the time that request is
            // sent, and a region changed now would change what was set.
            if iface.name == "wl_region" && matches!(desc.name, "add" | "subtract") {
                let rect = [msg.int(0), msg.int(1), msg.int(2), msg.int(3)];
                self.shared.region_edits.entry(msg.id).or_default().push((desc.name == "add", rect));
            }
            self.hold(msg);
            return;
        }
        let child = msg.new_id().and_then(|n| self.shared.kinds.get(&n).copied());
        if msg.id >= SERVER_START && desc.is_destructor {
            self.shared.kinds.remove(&msg.id);
        }
        // A program can bind a name the main connection announced
        // after the split. Resolve it on each screen before dispatch.
        if (iface.name, desc.name) == ("wl_registry", "bind")
            && let Some(g) = self.globals.iter().find(|g| g.name == msg.uint(0) && g.up.is_some())
            && shared(g.iface.name)
            && g.iface.name.as_bytes() == msg.str(1)
            && msg.uint(2) <= g.up_version
        {
            for side in &mut self.sides {
                if !side.globals.iter().any(|old| old.name == g.name) {
                    side.globals.push(super::Global { up: None, up_version: 0, ..g.clone() });
                    side.match_shared_globals();
                }
            }
        }
        let holders = self.holders(msg.id);
        let to = match holders.len() {
            0 => return self.nowhere(&msg, desc.is_destructor, child),
            1 => self.lone(holders[0], &msg, iface.name, desc.name),
            _ => self.choose(&msg, iface.name, desc, child, &holders),
        };
        if to.is_empty() {
            return;
        }
        let edits = if iface.name == "wl_surface" && matches!(desc.name, "set_input_region" | "set_opaque_region") { self.shared.region_edits.get(&msg.uint(0)).cloned() } else { None };
        self.seq += 1;
        let seq = self.seq;
        let mut msg = Some(msg);
        for (n, &i) in to.iter().enumerate() {
            let m = if n + 1 == to.len() { msg.take() } else { msg.as_ref().and_then(|m| m.dup().ok()) };
            let Some(m) = m else { continue };
            let part = self.part_mut(i);
            // (Told the id's end once: by the first that has it.)
            if desc.is_destructor && n > 0 && ours(m.id) {
                part.quiet.insert(m.id);
            }
            if let Some(edits) = &edits {
                part.set_edited_region(m, edits);
            } else {
                part.accept(m, child, Some(seq));
            }
        }
    }

    /// A setter copies the region at that instant. A visible window can
    /// take a later copy while a launching window waits for the old one.
    /// Send the edits only to this display, then restore the region there.
    fn set_edited_region(&mut self, setter: Msg, edits: &Rects) {
        let id = setter.uint(0);
        let Some(Obj { iface, x: Extra::Region(before), .. }) = self.objs.get(&id).filter(|o| o.live()) else {
            self.request(setter);
            return;
        };
        let iface = *iface;
        let before = before.clone();
        let change = |add, [x, y, w, h]: [i32; 4]| Msg::new(id, request(iface, if add { "add" } else { "subtract" }), vec![Arg::Int(x), Arg::Int(y), Arg::Int(w), Arg::Int(h)]);
        for &(add, rect) in edits {
            self.request(change(add, rect));
        }
        self.request(setter);
        // Subtract the area the edits could have added. Replaying the
        // original coordinates also restores anything they removed.
        for &(add, rect) in edits {
            if add {
                self.send_up(change(false, rect));
            }
        }
        for &(add, rect) in &before {
            self.send_up(change(add, rect));
        }
        if let Some(Extra::Region(rects)) = self.objs.get_mut(&id).map(|o| &mut o.x) {
            rects.truncate(before.len());
        }
    }

    fn could_launch_elsewhere(&self, surface: u32) -> bool {
        if self.shared.launches.is_empty() || self.shared.pictured_launches.contains(&surface) {
            return false;
        }
        let Some(made) = self.new_toplevel(surface) else { return false };
        self.shared.launches.iter().any(|launch| launch.after < made && launch.expires > Instant::now() && (launch.new_window || launch.to != self.away))
    }

    fn new_toplevel(&self, surface: u32) -> Option<u64> {
        let o = self.objs.get(&surface).filter(|o| o.live())?;
        let Extra::Surface(s) = &o.x else { return None };
        let role = s.xdg.and_then(|x| self.role(x))?;
        let role = &self.objs[&role];
        let has_parent = role.slots.iter().any(|(_, m, _, _)| role.iface.requests[m.op as usize].name == "set_parent" && m.uint(0) != 0);
        (role.iface.name == "xdg_toplevel" && !has_parent && s.current.buffer().is_none()).then_some(o.seq)
    }

    /// This request waits for a new window's launch.
    fn hold(&mut self, msg: Msg) {
        self.shared.awaiting_names.extend(msg.args.iter().filter_map(|a| if let Arg::Object(o) = a { Some(*o) } else { None }));
        self.shared.awaiting_picture.push_back(msg);
    }

    /// This window waits no longer. Everything waiting is handed out again
    /// in the program's order: what still has to wait does so again.
    fn unhold_picture(&mut self, surface: u32) {
        self.shared.pictured_launches.insert(surface);
        if self.shared.awaiting_surfaces.contains(&surface) {
            self.shared.awaiting_surfaces.clear();
            self.shared.awaiting_names.clear();
            self.shared.region_edits.clear();
            let mut waiting = std::mem::take(&mut self.shared.awaiting_picture);
            waiting.append(&mut self.shared.inbox);
            self.shared.inbox = waiting;
        }
    }

    /// Make a token on the compositor that delivered its seat serial.
    /// Its optional source surface must be on that connection as well.
    fn request_launch_token(&mut self, msg: Msg, name: &str) {
        let id = msg.id;
        match name {
            "commit" => {
                let requests = self.shared.token_requests.remove(&id).unwrap();
                let (iface, version) = self.shared.kinds[&id];
                let serial = requests.iter().find(|m| m.op == request(iface, "set_serial")).map(|m| m.uint(0));
                let source = requests.iter().find(|m| m.op == request(iface, "set_surface")).map(|m| m.uint(0));
                let input = self.shared.launch_input.iter().rev().copied().find(|input| serial == Some(input.serial) && source.is_none_or(|s| s == input.surface) && input.expires > Instant::now());
                let there = input.map_or(0, |input| self.index(input.key));
                let at = if self.part(there).has(requests[0].id) { there } else { 0 };
                if let Some(input) = input.filter(|input| input.key == self.part(at).key()) {
                    self.shared.token_origins.insert(id, input);
                }
                for (i, msg) in requests.into_iter().chain([msg]).enumerate() {
                    self.seq += 1;
                    let seq = self.seq;
                    self.part_mut(at).accept(msg, (i == 0).then_some((iface, version)), Some(seq));
                }
            }
            "destroy" => {
                self.shared.token_requests.remove(&id);
                self.shared.kinds.remove(&id);
                self.send_down(delete_id(id));
            }
            _ => {
                let setters = self.shared.token_requests.get_mut(&id).unwrap();
                // Always keep the creation, and keep only the last value of each setter.
                if let Some(i) = setters.iter().enumerate().skip(1).find_map(|(i, m)| (m.op == msg.op).then_some(i)) {
                    setters.remove(i);
                }
                setters.push(msg);
            }
        }
    }

    /// The one request which names both a launch and its new surface.
    /// An ordinary activation of an existing window is sent as usual. A
    /// token reserved for a new launch cannot be spent by an old surface.
    fn route_launch(&mut self, msg: &Msg) -> LaunchRoute {
        let Some(i) = self.shared.launches.iter().position(|launch| launch.token == msg.str(0)) else { return LaunchRoute::Here };
        let launch = &self.shared.launches[i];
        let surface = msg.uint(1);
        let fresh = self.new_toplevel(surface).is_some_and(|made| made > launch.after);
        if !fresh || launch.expires <= Instant::now() {
            if launch.new_window {
                return LaunchRoute::Discard;
            }
            self.shared.launches.remove(i);
            return LaunchRoute::Here;
        }
        let to = self.shared.launches.remove(i).unwrap().to;
        if self.away == to {
            return LaunchRoute::Identified;
        }
        if self.split(surface, to).is_ok() { LaunchRoute::Replaying } else { LaunchRoute::Discard }
    }

    /// A request on an object no connection has (its window's connection
    /// ended): answered here, so the program's ids end as it expects.
    fn nowhere(&mut self, msg: &Msg, destructor: bool, child: Option<(&'static Interface, u32)>) {
        if let (Some(new), Some((child, version))) = (msg.new_id(), child) {
            self.seq += 1;
            let mut o = Obj::new(child, version, self.seq);
            o.unsent = false;
            o.zombie = true;
            self.objs.insert(new, o);
        }
        if destructor && ours(msg.id) {
            self.send_down(delete_id(msg.id));
        }
    }

    /// A request on an object one connection has: what that connection
    /// must have first, and where it goes (nowhere: dropped).
    fn lone(&mut self, at: usize, msg: &Msg, iface: &str, name: &str) -> Vec<usize> {
        match (iface, name) {
            ("xdg_toplevel", "set_parent") if at == 0 => {
                let there = self.holders(msg.uint(0)).first().copied().unwrap_or(0);
                if there != 0
                    && let Some(surface) = self.made_for(msg.id)
                {
                    let family = self.family(surface);
                    if self.transfer(&family, there) {
                        return vec![there];
                    }
                }
            }
            // A buffer the main connection made, shown in a window
            // elsewhere. (One that can't be made there isn't attached:
            // named as none, it would take the window off the screen.)
            ("wl_surface", "attach") if at != 0 => {
                let buffer = msg.uint(0);
                if buffer != 0 && !self.part(at).has(buffer) && !self.bring(buffer, at) {
                    return Vec::new();
                }
            }
            // A new surface becoming a popup of a window elsewhere goes
            // there first.
            ("xdg_surface", "get_popup") if at == 0 => {
                let parent = msg.uint(1);
                let there = self.holders(parent).first().copied().unwrap_or(0);
                let surface = match self.objs.get(&msg.id).map(|o| &o.x) {
                    Some(Extra::XdgSurface { surface, .. }) => *surface,
                    _ => 0,
                };
                if parent != 0 && there != 0 && surface != 0 {
                    let family = self.family(surface);
                    if self.transfer(&family, there) {
                        return vec![there];
                    }
                }
            }
            _ => {}
        }
        vec![at]
    }

    /// A request on an object every connection has: which of them it is
    /// for.
    fn choose(&mut self, msg: &Msg, iface: &str, desc: &MessageDesc, child: Option<(&'static Interface, u32)>, holders: &[usize]) -> Vec<usize> {
        let one = |i: usize| if holders.contains(&i) { vec![i] } else { vec![0] };
        match (iface, desc.name) {
            ("xdg_activation_v1", "activate") => return one(self.holders(msg.uint(1)).first().copied().unwrap_or(0)),
            // Where the pointer is. (A cursor the program draws is a
            // surface of the main connection's: not shown elsewhere.)
            ("wl_pointer", "set_cursor") => {
                let i = self.owner(msg.id);
                let surface = msg.uint(1);
                return if surface != 0 && !self.part(i).has(surface) { Vec::new() } else { one(i) };
            }
            ("wp_cursor_shape_device_v1", "set_shape") => {
                let pointer = self.objs.get(&msg.id).and_then(|o| o.create.as_ref()).map_or(0, |c| c.uint(1));
                return one(self.owner(pointer));
            }
            // Where it is typed into: that display's selection.
            ("wl_data_device", "set_selection") => {
                let keyboard = self.shared.owner.iter().find(|(d, _)| self.shared.kinds.get(d).is_some_and(|k| k.0.name == "wl_keyboard")).map(|(_, k)| *k);
                return one(keyboard.map_or(0, |k| self.index(k)));
            }
            ("wl_data_device", "start_drag") => return one(self.holders(msg.uint(1)).first().copied().unwrap_or(0)),
            ("xdg_wm_base", "pong") => {
                let serial = msg.uint(0);
                let key = self.shared.pings.iter().position(|p| p.0 == serial).and_then(|i| self.shared.pings.remove(i)).map_or(0, |p| p.1);
                return one(self.index(key));
            }
            // (Answered by the main connection alone.)
            ("wl_display", "sync") => return vec![0],
            _ => {}
        }
        let Some((child, _)) = child else { return holders.to_vec() };
        if shared(child.name) {
            return holders.to_vec();
        }
        // What is made for a surface is made where the surface is (the
        // last it names: a subsurface's parent); anything else, on the
        // main connection.
        let mut anchor = None;
        for (i, t) in desc.signature.iter().enumerate() {
            let named = msg.uint(i);
            if matches!(t, ArgumentType::Object(_)) && named != 0 && self.shared.kinds.get(&named).is_some_and(|k| !shared(k.0.name)) {
                anchor = Some(named);
            }
        }
        let Some(at) = anchor.and_then(|a| self.holders(a).first().copied()) else { return vec![0] };
        if (iface, desc.name) == ("wl_subcompositor", "get_subsurface") && at != 0 && self.has(msg.uint(1)) {
            let family = self.family(msg.uint(1));
            if !self.transfer(&family, at) {
                return vec![0];
            }
        }
        one(at)
    }

    // ---- what the app_servers say ------------------------------------------

    /// The connection whose input device `dev` the program has.
    fn owner(&self, dev: u32) -> usize {
        self.shared.owner.get(&dev).map_or(0, |k| self.index(*k))
    }

    fn deliver(&mut self) {
        if self.outbox.is_none() {
            return;
        }
        loop {
            let mut any = false;
            for i in 0..=self.sides.len() {
                let part = self.part_mut(i);
                let key = part.key();
                let msgs = part.outbox.as_mut().map(std::mem::take).unwrap_or_default();
                any |= !msgs.is_empty();
                for m in msgs {
                    self.say(i, key, m);
                }
            }
            if !any {
                break;
            }
        }
    }

    fn holds_buffer(&self, buffer: BufferId) -> bool {
        let Some(o) = self.objs.get(&buffer.id).filter(|o| o.live() && o.seq == buffer.seq) else { return false };
        matches!(o.x, Extra::Buffer { busy: true, .. })
            || self.objs.values().any(|o| o.live() && matches!(&o.x, Extra::Surface(s) if s.current.buffer() == Some(buffer) || s.pending.buffer() == Some(buffer)))
    }

    fn say(&mut self, i: usize, key: usize, m: Msg) {
        if let Some(&(iface, version)) = self.shared.kinds.get(&m.id) {
            let name = iface.events.get(m.op as usize).map_or("", |d| d.name);
            let pass = match iface.name {
                "wl_display" if name == "delete_id" => {
                    let id = m.uint(0);
                    self.shared.token_origins.remove(&id);
                    self.shared.kinds.remove(&id);
                    self.shared.owner.remove(&id);
                    self.shared.leave_frame.retain(|(_, d)| *d != id);
                    self.shared.shown.remove(&id);
                    self.shared.at.retain(|(_, d), _| *d != id);
                    self.shared.keymap.retain(|(_, d), _| *d != id);
                    self.shared.modifiers.retain(|(_, d), _| *d != id);
                    self.shared.repeat.retain(|(_, d), _| *d != id);
                    true
                }
                "wl_buffer" if name == "release" => {
                    // Taking a surface off an app_server makes that one
                    // release its buffer while another connection now holds
                    // or is about to show it: don't release it to the
                    // program until no other connection holds it.
                    let held_elsewhere = self.part(i).buffer_id(m.id).is_some_and(|b| (0..=self.sides.len()).any(|j| j != i && self.part(j).holds_buffer(b)));
                    !held_elsewhere
                }
                "wl_pointer" => self.pointer_said(key, &m, iface, version, name),
                "wl_keyboard" => self.keyboard_said(key, &m, iface, name),
                "xdg_wm_base" if name == "ping" => {
                    self.shared.pings.push_back((m.uint(0), key));
                    if self.shared.pings.len() > 64 {
                        self.shared.pings.pop_front();
                    }
                    true
                }
                "xdg_activation_token_v1" if name == "done" => {
                    if let Some(input) = self.shared.token_origins.remove(&m.id).filter(|input| input.key == key)
                        && !m.str(0).is_empty()
                        && self.shared.launches.len() < MAX_LAUNCHES
                    {
                        self.shared.launches.push_back(Launch { token: m.str(0).to_vec(), to: self.part(i).away.clone(), after: input.after, expires: input.expires, new_window: false });
                    }
                    true
                }
                _ => true,
            };
            if pass && !self.sides.is_empty() {
                let surface = match (iface.name, name) {
                    ("wl_pointer", "button") | ("wl_keyboard", "key") if m.uint(3) == 1 => self.shared.at.get(&(key, m.id)).map(|a| a.surface),
                    ("wl_touch", "down") => Some(m.uint(2)),
                    _ => None,
                };
                if let Some(surface) = surface {
                    self.shared.launch_input.push_back(LaunchInput { serial: m.uint(0), key, surface, after: self.seq, expires: Instant::now() + LAUNCH_LIFETIME });
                    if self.shared.launch_input.len() > MAX_LAUNCHES {
                        self.shared.launch_input.pop_front();
                    }
                }
            }
            if !pass {
                return;
            }
        }
        // (An object of an app_server's is the program's to ask of now.)
        if let Some(new) = m.new_id()
            && let Some(o) = self.part(i).objs.get(&new)
        {
            self.shared.kinds.insert(new, (o.iface, o.version));
        }
        self.down.send(m);
    }

    /// The program's device `dev` is `key`'s app_server's now: it leaves
    /// the surface it was in on another's, and (unless that app_server's
    /// own enter follows) enters the one it is in on this one.
    fn pointer_to(&mut self, key: usize, dev: u32, iface: &'static Interface, version: u32, enter: bool) {
        let was = self.shared.owner.insert(dev, key);
        if was == Some(key) {
            return;
        }
        let frame = |c: &mut Client| {
            if version >= 5 {
                c.down.send(Msg::new(dev, event(iface, "frame"), vec![]));
            }
        };
        if let Some(a) = was.and_then(|w| self.shared.at.get(&(w, dev))) {
            let leave = Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(a.surface)]);
            self.down.send(leave);
            frame(self);
        }
        if enter && let Some(a) = self.shared.at.get(&(key, dev)) {
            let enter = Msg::new(dev, event(iface, "enter"), vec![Arg::Uint(a.serial), Arg::Object(a.surface), Arg::Fixed(a.x), Arg::Fixed(a.y)]);
            self.down.send(enter);
            frame(self);
        }
    }

    /// A pointer's event from connection `key`: whether the program is
    /// to have it.
    fn pointer_said(&mut self, key: usize, m: &Msg, iface: &'static Interface, version: u32, name: &str) -> bool {
        let dev = m.id;
        match name {
            "enter" => {
                self.shared.leave_frame.remove(&(key, dev));
                self.shared.at.insert((key, dev), At { serial: m.uint(0), surface: m.uint(1), x: m.int(2), y: m.int(3) });
                self.pointer_to(key, dev, iface, version, false);
                true
            }
            "leave" => {
                let was_in = self.shared.at.remove(&(key, dev)).is_some();
                let ours = self.shared.owner.get(&dev) == Some(&key);
                if ours {
                    self.shared.owner.remove(&dev);
                }
                let pass = ours && was_in;
                if pass {
                    self.shared.leave_frame.insert((key, dev));
                }
                pass
            }
            // (Of what was said: one after a leave the program wasn't
            // told says nothing, but the frame ending a forwarded leave
            // must reach the program.)
            "frame" => self.shared.owner.get(&dev) == Some(&key) || self.shared.leave_frame.remove(&(key, dev)),
            _ => {
                if name == "motion"
                    && let Some(a) = self.shared.at.get_mut(&(key, dev))
                {
                    (a.x, a.y) = (m.int(1), m.int(2));
                }
                // (Not in a surface there: nothing to say it of.)
                if !self.shared.at.contains_key(&(key, dev)) {
                    return self.shared.owner.get(&dev).is_none_or(|k| *k == key);
                }
                self.pointer_to(key, dev, iface, version, true);
                // Clicking in a window on `key` whose app_server already
                // has keyboard focus on that connection hands keyboard
                // focus back to `key` too (so the caret shows without
                // waiting for the first keypress).
                if name == "button" && m.uint(3) == 1 {
                    let kbds: Vec<(u32, &'static Interface)> =
                        self.shared.at.keys().filter(|(k, _)| *k == key).filter_map(|(_, d)| self.shared.kinds.get(d).filter(|k| k.0.name == "wl_keyboard").map(|k| (*d, k.0))).collect();
                    for (kbd, kiface) in kbds {
                        self.keyboard_to(key, kbd, kiface, true, true);
                    }
                }
                true
            }
        }
    }

    fn keyboard_to(&mut self, key: usize, dev: u32, iface: &'static Interface, enter: bool, send_mods: bool) {
        let was = self.shared.owner.insert(dev, key);
        if was == Some(key) {
            return;
        }
        if let Some(a) = was.and_then(|w| self.shared.at.get(&(w, dev))) {
            let leave = Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(a.surface)]);
            self.down.send(leave);
        }
        // Its keys as that app_server reads them.
        if self.shared.shown.get(&dev) != Some(&key) {
            for kept in [&self.shared.keymap, &self.shared.repeat] {
                if let Some(m) = kept.get(&(key, dev)).and_then(|m| m.dup().ok()) {
                    self.down.send(m);
                }
            }
            self.shared.shown.insert(dev, key);
        }
        if enter && let Some(a) = self.shared.at.get(&(key, dev)) {
            let enter = Msg::new(dev, event(iface, "enter"), vec![Arg::Uint(a.serial), Arg::Object(a.surface), Arg::Array(Vec::new())]);
            self.down.send(enter);
            if send_mods && let Some(m) = self.shared.modifiers.get(&(key, dev)).and_then(|m| m.dup().ok()) {
                self.down.send(m);
            }
        }
    }

    fn keyboard_said(&mut self, key: usize, m: &Msg, iface: &'static Interface, name: &str) -> bool {
        let dev = m.id;
        let owner = self.shared.owner.get(&dev).copied();
        let shown = self.shared.shown.get(&dev).copied();
        match name {
            // Kept for when its app_server's keys come; the program's at
            // once if they are the ones it has (or it has none yet).
            "keymap" | "repeat_info" => {
                let kept = if name == "keymap" { &mut self.shared.keymap } else { &mut self.shared.repeat };
                if let Ok(copy) = m.dup() {
                    kept.insert((key, dev), copy);
                }
                let now = owner == Some(key) || (owner.is_none() && shown.is_none_or(|s| s == key));
                if now {
                    self.shared.shown.insert(dev, key);
                }
                now
            }
            "enter" => {
                self.shared.at.insert((key, dev), At { serial: m.uint(0), surface: m.uint(1), x: 0, y: 0 });
                self.keyboard_to(key, dev, iface, false, false);
                true
            }
            "leave" => {
                let was_in = self.shared.at.remove(&(key, dev)).is_some();
                if owner == Some(key) {
                    self.shared.owner.remove(&dev);
                }
                owner == Some(key) && was_in
            }
            _ => {
                if name == "modifiers"
                    && let Ok(copy) = m.dup()
                {
                    self.shared.modifiers.insert((key, dev), copy);
                }
                if !self.shared.at.contains_key(&(key, dev)) {
                    return owner.is_none_or(|k| k == key);
                }
                self.keyboard_to(key, dev, iface, true, name != "modifiers");
                true
            }
        }
    }

    /// A replacement on the main connection can have a fresh name for
    /// a global this screen still offers under its old one. Bind only
    /// when the screen has one candidate. Check each requested version
    /// at bind time, since earlier clients can still use a lower version.
    pub(super) fn match_shared_globals(&mut self) {
        for g in &mut self.globals {
            if g.up.is_some() || !shared(g.iface.name) {
                continue;
            }
            let mut offers = self.fresh.iter().filter(|f| f.1.name == g.iface.name);
            if let Some(&(up, _, version)) = offers.next()
                && offers.next().is_none()
            {
                g.up = Some(up);
                g.up_version = version;
            }
        }
    }

    /// A side's app_server said something: whether it is the program's
    /// to hear. What the main connection says for every window isn't
    /// (the globals, the seat's capabilities, the formats), nor that
    /// display's selection and drags (see the module's words).
    pub(super) fn side_event(&mut self, msg: &Msg, iface: &'static Interface, name: &str) -> bool {
        match (iface.name, name) {
            ("wl_display", "error") => {
                let what = self.objs.get(&msg.uint(0)).map_or("?", |o| o.iface.name);
                eprintln!("olo-wlproxy: pid {}: a window's own connection: app_server's error on {what}@{}: {} {}", self.pid, msg.uint(0), msg.uint(1), String::from_utf8_lossy(msg.str(2)));
                // Once (if away): the window is tried on the proxy's own
                // app_server. Already home or again: closed (`end_side`),
                // never the program.
                if let Some(side) = self.side.as_mut() {
                    side.errors += 1;
                    self.errored = side.errors > 1 || self.away.is_none();
                }
                self.away = None;
                false
            }
            ("wl_registry", _) if self.phase == Phase::Globals => true,
            ("wl_registry", "global_remove") => {
                let up = msg.uint(0);
                self.fresh.retain(|f| f.0 != up);
                for g in &mut self.globals {
                    if g.up == Some(up) {
                        g.up = None;
                    }
                }
                false
            }
            ("wl_registry", "global") => {
                let up = msg.uint(0);
                if let Some(known) = ifs::global(msg.str(1))
                    && shared(known.name)
                    && !self.fresh.iter().any(|f| f.0 == up)
                {
                    self.fresh.push((up, known, msg.uint(2).min(known.version)));
                    self.match_shared_globals();
                    if matches!(known.name, "wl_seat" | super::SHORTCUT_MANAGER) {
                        self.resume_inputs();
                    }
                }
                false
            }
            ("wl_seat", "capabilities") => {
                self.seat_capabilities(msg.id, msg.uint(0));
                false
            }
            ("wl_seat" | "wl_shm" | "zwp_linux_dmabuf_v1" | "wp_presentation" | "org_kde_kwin_server_decoration_manager", _) => false,
            ("wl_data_device", _) => {
                // An offer of that display's: let go of at once.
                if name == "data_offer"
                    && let Some(offer) = msg.new_id()
                    && let Some(o) = self.objs.get(&offer)
                {
                    let op = request(o.iface, "destroy");
                    self.send_up(Msg::new(offer, op, vec![]));
                    self.destroyed(offer);
                }
                false
            }
            _ => true,
        }
    }

    // ---- a window's connection ends -----------------------------------------

    /// Close the connections of windows that are no more (their last
    /// surface destroyed).
    fn reap(&mut self) {
        let mut i = 0;
        while i < self.sides.len() {
            let s = &self.sides[i];
            if s.phase == Phase::Live && s.gates == 0 && !s.objs.values().any(|o| o.iface.name == "wl_surface") {
                self.end_side(i, false);
            } else {
                i += 1;
            }
        }
    }

    /// Side `i` (from 0) ends: its app_server's connection closed, what
    /// the program still has of it answered for by the main connection.
    /// `failed`: its window was still there, and is asked to close.
    pub fn end_side(&mut self, i: usize, failed: bool) {
        // (What it had still to say, first.)
        self.deliver();
        let side = self.sides.remove(i);
        let key = side.key();
        for (.., notify) in side.graveyard.into_values() {
            if notify != 0 {
                self.send_down(delete_id(notify));
            }
        }
        let time = self.started.elapsed().as_millis() as u32;
        let mut closing = Vec::new();
        for (id, mut o) in side.objs {
            if id >= SERVER_START {
                self.shared.kinds.remove(&id);
            } else if ours(id) {
                if let Some(msg) = o.end_inhibition(id) {
                    self.send_down(msg);
                }
                if let Some(existing) = self.objs.get_mut(&id) {
                    // Still awaiting the main app_server's gate: keep it
                    // as a zombie once that gate clears so the program can
                    // still destroy it cleanly.
                    if existing.left {
                        existing.zombie = true;
                        if failed && o.iface.name == "xdg_toplevel" && !o.zombie {
                            closing.push((id, o.iface));
                        }
                    }
                    continue;
                }
                if o.destroyed {
                    self.send_down(delete_id(id));
                    continue;
                }
                if !o.zombie && o.iface.name == "wl_callback" {
                    self.send_down(Msg::new(id, event(o.iface, "done"), vec![Arg::Uint(time)]));
                    self.send_down(delete_id(id));
                    continue;
                }
                if !o.zombie && o.iface.name == "wp_presentation_feedback" {
                    self.send_down(Msg::new(id, event(o.iface, "discarded"), vec![]));
                    self.send_down(delete_id(id));
                    continue;
                }
                if failed && o.iface.name == "xdg_toplevel" && !o.zombie {
                    closing.push((id, o.iface));
                }
                let mut z = Obj::new(o.iface, o.version, o.seq);
                z.unsent = false;
                z.zombie = true;
                self.objs.insert(id, z);
            }
        }
        // Flush queued delete_ids / callback endings in order before leave/close.
        self.deliver();
        // The program's devices leave what they were in there.
        let devices: Vec<u32> = self.shared.owner.iter().filter(|(_, k)| **k == key).map(|(d, _)| *d).collect();
        for dev in devices {
            self.shared.owner.remove(&dev);
            let (Some(a), Some(&(iface, version))) = (self.shared.at.get(&(key, dev)), self.shared.kinds.get(&dev)) else { continue };
            self.down.send(Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(a.surface)]));
            if iface.name == "wl_pointer" && version >= 5 {
                self.down.send(Msg::new(dev, event(iface, "frame"), vec![]));
            }
        }
        self.shared.leave_frame.retain(|(k, _)| *k != key);
        self.shared.at.retain(|(k, _), _| *k != key);
        self.shared.keymap.retain(|(k, _), _| *k != key);
        self.shared.modifiers.retain(|(k, _), _| *k != key);
        self.shared.repeat.retain(|(k, _), _| *k != key);
        self.shared.shown.retain(|_, k| *k != key);
        self.shared.pings.retain(|p| p.1 != key);
        for (id, iface) in closing {
            self.down.send(Msg::new(id, event(iface, "close"), vec![]));
        }
    }

    // ---- asked from outside (`control`) -------------------------------------

    /// Whether this connection (or one of its sides) holds a toplevel window
    /// whose upstream `wl_surface` id is `surface` on an app_server matching
    /// `here`. (Programs like Chrome open more than one Wayland connection
    /// under the same pid; `control` moves the connection that owns it.)
    pub fn has_window(&self, surface: u32, here: &dyn Fn(&Option<PathBuf>) -> bool) -> bool {
        self.window_binding(surface, here).is_some()
    }

    /// The connection, upstream generation and surface that a move refers to.
    pub fn window_binding(&self, surface: u32, here: &dyn Fn(&Option<PathBuf>) -> bool) -> Option<(u64, i32, u64)> {
        for s in &self.sides {
            let theirs = s.xlate.as_ref().and_then(|x| x.down(surface)).and_then(|id| s.objs.get(&id)).filter(|o| o.iface.name == "wl_surface");
            if let Some(surface) = theirs
                && here(&s.away)
            {
                return Some((s.control_id, s.server, surface.seq));
            }
        }
        if !here(&self.away) {
            return None;
        }
        let object = self.objs.get(&surface)?;
        if let Extra::Surface(s) = &object.x
            && object.live()
            && s.xdg.and_then(|x| self.role(x)).is_some_and(|r| self.objs[&r].iface.name == "xdg_toplevel")
        {
            Some((self.control_id, self.server, object.seq))
        } else {
            None
        }
    }

    /// Whether this connection (or any of its sides) holds a live toplevel.
    pub fn has_any_window(&self) -> bool {
        let has_tl = |c: &Client| c.objs.values().any(|o| o.live() && o.iface.name == "xdg_toplevel");
        has_tl(self) || self.sides.iter().any(has_tl)
    }

    /// The window whose surface its app_server knows as `surface`, on the
    /// app_server `here` says this connection or one of its sides is on,
    /// goes to the one at `to` (None: the proxy's own). Its other windows
    /// stay.
    pub fn move_window(&mut self, surface: u32, here: &dyn Fn(&Option<PathBuf>) -> bool, to: Option<PathBuf>) -> Res {
        for idx in 0..self.sides.len() {
            let s = &self.sides[idx];
            let theirs = s.xlate.as_ref().and_then(|x| x.down(surface)).is_some_and(|id| s.objs.get(&id).is_some_and(|o| o.iface.name == "wl_surface"));
            if here(&s.away) && theirs {
                let res = self.sides[idx].move_to(to);
                if res.is_ok() {
                    self.refresh_avoid(idx);
                }
                return res;
            }
        }
        if !here(&self.away) {
            return Err(format!("it has no window whose surface is {surface} there"));
        }
        if self.away == to {
            return Ok(());
        }
        self.split(surface, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{HELLO, HELLO_LEN};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    const SHORTCUTS: &[u8] = b"zwp_keyboard_shortcuts_inhibit_manager_v1";

    fn dummy_fd() -> OwnedFd {
        let (a, _b) = UnixStream::pair().unwrap();
        OwnedFd::from(a)
    }

    fn hello_reply(pid: i32) -> [u8; HELLO_LEN] {
        let mut buf = [0u8; HELLO_LEN];
        buf[..4].copy_from_slice(HELLO);
        buf[4..8].copy_from_slice(&1u32.to_ne_bytes());
        buf[8..12].copy_from_slice(&pid.to_ne_bytes());
        buf
    }

    /// Stand-in app_server enforcing libwayland-server's `wl_map` rules:
    /// every object id must exist, every `new_id` must be free and at most
    /// one past the highest id seen so far.
    struct FakeServer {
        conn: Conn,
        globals: Vec<(u32, &'static [u8], u32)>,
        objs: HashMap<u32, &'static Interface>,
        max_id: u32,
        /// `wl_surface` -> (`xdg_surface`, `xdg_toplevel`, configured)
        xdg_of: HashMap<u32, (u32, Option<u32>, bool)>,
        /// `wl_surface` -> currently attached `wl_buffer`
        attached: HashMap<u32, u32>,
        next_serial: u32,
        /// All requests received in order: `(id, iface_name, req_name, msg)`.
        log: Vec<(u32, &'static str, &'static str, Msg)>,
    }

    impl FakeServer {
        fn new(sock: UnixStream) -> FakeServer {
            let mut objs = HashMap::new();
            objs.insert(1, ifs::display());
            let globals: Vec<(u32, &[u8], u32)> = vec![
                (1, b"wl_compositor", 4),
                (2, b"wl_shm", 1),
                (3, b"xdg_wm_base", 2),
                (4, b"wl_seat", 7),
                (5, b"wl_subcompositor", 1),
                (6, b"xdg_activation_v1", 1),
                (7, b"wl_data_device_manager", 3),
                (8, SHORTCUTS, 1),
            ];
            FakeServer { conn: Conn::new(sock).unwrap(), globals, objs, max_id: 1, xdg_of: HashMap::new(), attached: HashMap::new(), next_serial: 100, log: Vec::new() }
        }

        fn accept_hello(&mut self, server_pid: i32) {
            let _ = self.conn.fill();
            let hello = self.conn.take_raw(HELLO_LEN).expect("TBPX hello");
            assert_eq!(&hello[..4], HELLO);
            self.conn.send_raw(&hello_reply(server_pid));
            self.conn.flush().unwrap();
        }

        /// Drain and validate all pending requests, replying to `get_registry`,
        /// `sync`, initial role `commit`s, and destructors (sending `delete_id`
        /// and releasing a surface's buffer on destroy, like Smithay does).
        fn step(&mut self) {
            let _ = self.conn.fill();
            let disp = ifs::display();
            let reg_if = disp.requests[1].child_interface.unwrap();
            let cb_if = disp.requests[0].child_interface.unwrap();
            let wl_buf = ifs::global(b"wl_shm").unwrap().requests[0].child_interface.unwrap().requests[0].child_interface.unwrap();
            while let Ok(Some((id, op, len))) = self.conn.peek() {
                let body = self.conn.inbuf[8..len].to_vec();
                self.conn.inbuf.drain(..len);
                let iface = *self.objs.get(&id).unwrap_or_else(|| panic!("request op={op} to unknown object {id}"));
                let desc = &iface.requests[op as usize];
                let msg = decode(id, op, &body, desc.signature, &mut self.conn.infds).expect("decode request");
                if let Some(new) = msg.new_id() {
                    assert!(new >= 2 && new <= self.max_id + 1, "libwayland invalid new_id {new} (max_id={})", self.max_id);
                    assert!(!self.objs.contains_key(&new), "duplicate live id {new}");
                    let child = if iface.name == "wl_registry" { ifs::global(msg.str(1)).expect("known global") } else { desc.child_interface.expect("child iface") };
                    self.max_id = self.max_id.max(new);
                    self.objs.insert(new, child);
                    match (iface.name, desc.name) {
                        ("wl_display", "get_registry") => {
                            for &(name, gname, ver) in &self.globals {
                                self.conn.send(Msg::new(new, event(reg_if, "global"), vec![Arg::Uint(name), Arg::Str(Some(gname.to_vec())), Arg::Uint(ver)]));
                            }
                        }
                        ("wl_display", "sync") => {
                            self.conn.send(Msg::new(new, event(cb_if, "done"), vec![Arg::Uint(0)]));
                            self.conn.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(new)]));
                            self.objs.remove(&new);
                        }
                        ("xdg_wm_base", "get_xdg_surface") => {
                            self.xdg_of.insert(msg.uint(1), (new, None, false));
                        }
                        ("xdg_surface", "get_toplevel") => {
                            if let Some(entry) = self.xdg_of.values_mut().find(|e| e.0 == id) {
                                entry.1 = Some(new);
                            }
                        }
                        _ => {}
                    }
                }
                if iface.name == "wl_surface" && desc.name == "attach" {
                    let b = msg.uint(0);
                    if b == 0 {
                        self.attached.remove(&id);
                    } else {
                        assert!(self.objs.contains_key(&b), "attach unknown buffer {b}");
                        self.attached.insert(id, b);
                    }
                }
                if iface.name == "wl_surface"
                    && desc.name == "commit"
                    && let Some((xdg, Some(tl), configured)) = self.xdg_of.get_mut(&id)
                    && !*configured
                {
                    *configured = true;
                    let tl_if = self.objs[tl];
                    let xdg_if = self.objs[xdg];
                    self.next_serial += 1;
                    let serial = self.next_serial;
                    self.conn.send(Msg::new(*tl, event(tl_if, "configure"), vec![Arg::Int(800), Arg::Int(600), Arg::Array(vec![])]));
                    self.conn.send(Msg::new(*xdg, event(xdg_if, "configure"), vec![Arg::Uint(serial)]));
                }
                if desc.is_destructor {
                    if iface.name == "wl_surface" {
                        self.xdg_of.remove(&id);
                        // Smithay releases any attached buffer on surface destroy.
                        if let Some(b) = self.attached.remove(&id)
                            && self.objs.contains_key(&b)
                        {
                            self.conn.send(Msg::new(b, event(wl_buf, "release"), vec![]));
                        }
                    }
                    self.objs.remove(&id);
                    self.conn.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(id)]));
                }
                self.log.push((id, iface.name, desc.name, msg));
            }
            self.conn.flush().unwrap();
        }

        fn send(&mut self, msg: Msg) {
            self.conn.send(msg);
            self.conn.flush().unwrap();
        }

        /// Each connection has one window and one seat in these tests.
        fn shortcut_request(&self) -> &Msg {
            let mut requests = self.log.iter().filter(|e| e.2 == "inhibit_shortcuts");
            let msg = &requests.next().expect("inhibit_shortcuts on the window's connection").3;
            assert!(requests.next().is_none(), "duplicate inhibitor");
            let global = self.globals.iter().find(|g| g.1 == SHORTCUTS).unwrap().0;
            assert!(self.log.iter().any(|e| e.2 == "bind" && e.3.uint(0) == global && e.3.new_id() == Some(msg.id)));
            assert!(self.xdg_of.contains_key(&msg.uint(1)));
            assert_eq!(self.objs[&msg.uint(2)].name, "wl_seat");
            msg
        }
    }

    #[test]
    fn launches_after_a_split_route_the_exact_new_surface_before_any_picture() {
        let mut rig = Rig::new(2);
        let activation = ifs::global(b"xdg_activation_v1").unwrap();
        let registry = rig.kinds[&2];
        rig.kinds.insert(18, activation);
        rig.down.send(Msg::new(2, request(registry, "bind"), vec![Arg::Uint(6), Arg::Str(Some(b"xdg_activation_v1".to_vec())), Arg::Uint(1), Arg::NewId(18)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let screen = Some(PathBuf::from("/screen-b"));
        rig.client.split(10, screen.clone()).unwrap();
        let mut old_screen = rig.connect_side(0, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut old_screen]);
        }

        // Interleave two windows and spend the second launch's token first.
        rig.client.register_launch(b"screen-launch".to_vec(), screen).unwrap();
        rig.client.register_launch(b"desktop-launch".to_vec(), None).unwrap();
        let activate = |token: &[u8], surface| Msg::new(18, request(activation, "activate"), vec![Arg::Str(Some(token.to_vec())), Arg::Object(surface)]);
        rig.down.send(activate(b"screen-launch", 14));
        for s in [19, 22] {
            let (comp, wm, surf, xdg, tl) = (rig.kinds[&3], rig.kinds[&5], rig.kinds[&10], rig.kinds[&11], rig.kinds[&12]);
            rig.kinds.extend([(s, surf), (s + 1, xdg), (s + 2, tl)]);
            rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(s)]));
            rig.down.send(Msg::new(5, request(wm, "get_xdg_surface"), vec![Arg::NewId(s + 1), Arg::Object(s)]));
            rig.down.send(Msg::new(s + 1, request(xdg, "get_toplevel"), vec![Arg::NewId(s + 2)]));
            rig.down.send(Msg::new(s, request(surf, "commit"), vec![]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut old_screen]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        for s in [19, 22] {
            let serial = events.iter().find(|e| e.0 == s + 1 && e.2 == "configure").unwrap().3.uint(0);
            rig.down.send(Msg::new(s + 1, request(rig.kinds[&11], "ack_configure"), vec![Arg::Uint(serial)]));
        }
        let pool = rig.kinds[&9];
        let surf = rig.kinds[&10];
        rig.kinds.extend([(25, rig.kinds[&13]), (26, rig.kinds[&13])]);
        let display = |surface, buffer, conn: &mut Conn| {
            conn.send(Msg::new(9, request(pool, "create_buffer"), vec![Arg::NewId(buffer), Arg::Int(0), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
            conn.send(Msg::new(surface, request(surf, "attach"), vec![Arg::Object(buffer), Arg::Int(0), Arg::Int(0)]));
            conn.send(Msg::new(surface, request(surf, "commit"), vec![]));
        };
        rig.srv1.log.clear();
        display(22, 25, &mut rig.down);
        display(19, 26, &mut rig.down);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut old_screen]);
        assert!(!rig.srv1.attached.contains_key(&22), "a launch here can still name another workspace");
        assert!(!rig.srv1.attached.contains_key(&19), "the first picture waits for the launch's activation");
        rig.down.send(activate(b"desktop-launch", 22));
        rig.down.send(activate(b"screen-launch", 19));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut old_screen]);
        assert_eq!(rig.client.sides.len(), 2, "the screen launch needs a connection to its compositor");
        let mut new_screen = rig.connect_side(1, 202);
        for _ in 0..8 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut old_screen, &mut new_screen]);
        }
        let dest = rig.client.sides[1].xlate.as_ref().unwrap().up_id(19).unwrap();
        assert_eq!(rig.srv1.attached.get(&22), Some(&25));
        assert!(new_screen.attached.contains_key(&dest));
        assert!(!rig.srv1.log.iter().any(|(id, _, name, _)| *id == 19 && *name == "attach"), "the first buffer went to the desktop");
        assert!(rig.srv1.attached.contains_key(&14) && !old_screen.attached.is_empty(), "the already open windows stay on their own compositors");
        let activation = new_screen.log.iter().position(|(_, _, name, msg)| *name == "activate" && msg.str(0) == b"screen-launch").unwrap();
        let first = new_screen.log.iter().position(|(id, _, name, _)| *name == "attach" && *id == dest).unwrap();
        assert!(activation < first);
    }

    /// One visible window (10) and two new ones (15 and 18) with a shared region (23).
    fn opening_pair(tokens: &[&[u8]]) -> Rig {
        let mut rig = Rig::new(1);
        let (comp, wm, pool, surf, xdg, tl, buf) = (rig.kinds[&3], rig.kinds[&5], rig.kinds[&9], rig.kinds[&10], rig.kinds[&11], rig.kinds[&12], rig.kinds[&13]);
        let reg = comp.requests[request(comp, "create_region") as usize].child_interface.unwrap();
        let activation = ifs::global(b"xdg_activation_v1").unwrap();
        rig.kinds.extend([(14, activation), (21, buf), (22, buf), (23, reg)]);
        let bind = vec![Arg::Uint(6), Arg::Str(Some(b"xdg_activation_v1".to_vec())), Arg::Uint(1), Arg::NewId(14)];
        rig.down.send(Msg::new(2, request(rig.kinds[&2], "bind"), bind));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        for token in tokens {
            rig.client.register_launch(token.to_vec(), None).unwrap();
        }
        for s in [15, 18] {
            rig.kinds.extend([(s, surf), (s + 1, xdg), (s + 2, tl)]);
            rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(s)]));
            rig.down.send(Msg::new(5, request(wm, "get_xdg_surface"), vec![Arg::NewId(s + 1), Arg::Object(s)]));
            rig.down.send(Msg::new(s + 1, request(xdg, "get_toplevel"), vec![Arg::NewId(s + 2)]));
            rig.down.send(Msg::new(s, request(surf, "commit"), vec![]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        for s in [15, 18] {
            let serial = events.iter().find(|e| e.0 == s + 1 && e.2 == "configure").unwrap().3.uint(0);
            rig.down.send(Msg::new(s + 1, request(xdg, "ack_configure"), vec![Arg::Uint(serial)]));
        }
        for b in [21, 22] {
            rig.down.send(Msg::new(9, request(pool, "create_buffer"), vec![Arg::NewId(b), Arg::Int(0), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
        }
        rig.down.send(Msg::new(3, request(comp, "create_region"), vec![Arg::NewId(23)]));
        rig
    }

    fn region_commit(rig: &mut Rig, surface: u32, buffer: Option<u32>, setter: &str) {
        let iface = rig.kinds[&surface];
        if let Some(b) = buffer {
            rig.down.send(Msg::new(surface, request(iface, "attach"), vec![Arg::Object(b), Arg::Int(0), Arg::Int(0)]));
        }
        rig.down.send(Msg::new(surface, request(iface, setter), vec![Arg::Object(23)]));
        rig.down.send(Msg::new(surface, request(iface, "commit"), vec![]));
    }

    fn waiting_pair() -> Rig {
        let mut rig = opening_pair(&[b"launch"]);
        for (s, b) in [(15, 21), (18, 22)] {
            region_commit(&mut rig, s, Some(b), "set_opaque_region");
        }
        rig.destroy(23);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        assert!([15, 18].iter().all(|s| !rig.srv1.attached.contains_key(s)), "both pictures wait for the launch");
        rig.srv1.log.clear();
        rig
    }

    fn activate(rig: &mut Rig, token: &[u8], surface: u32) {
        rig.down.send(Msg::new(14, request(rig.kinds[&14], "activate"), vec![Arg::Str(Some(token.to_vec())), Arg::Object(surface)]));
        for _ in 0..2 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        }
    }

    #[test]
    fn waiting_windows_that_share_a_region_are_sent_in_order() {
        for named in [15, 18] {
            let mut rig = waiting_pair();
            activate(&mut rig, b"launch", named);
            let sent: Vec<_> = rig.srv1.log.iter().filter(|(id, ..)| [15, 18, 23].contains(id)).map(|&(id, _, name, _)| (id, name)).collect();
            let window = |s| [(s, "attach"), (s, "set_opaque_region"), (s, "commit")];
            assert_eq!(sent, [&window(15)[..], &window(18), &[(23, "destroy")]].concat(), "the token named {named}");
        }
    }

    #[test]
    fn closing_a_waiting_window_discards_its_picture_and_keeps_the_other() {
        let mut rig = waiting_pair();
        // The program destroys the toplevel before its xdg_surface and wl_surface.
        for id in [17, 16, 15] {
            rig.destroy(id);
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        assert!(!rig.srv1.log.iter().any(|e| e.0 == 15 && e.2 == "commit"), "committed the closing window");
        assert!(!rig.srv1.attached.contains_key(&18));
        rig.assert_deleted(&[15, 16, 17]);
        activate(&mut rig, b"launch", 18);
        assert_eq!(rig.srv1.attached.get(&18), Some(&22));
        rig.assert_deleted(&[23]);
    }

    /// Sample three points in the region at the time the server received the
    /// setter. The setter copies the region, even if it changes before commit.
    fn committed_region(server: &FakeServer, surface: u32, setter: &str) -> [bool; 3] {
        let mut regions = HashMap::new();
        let (mut pending, mut committed) = (None, None);
        for &(id, iface, name, ref msg) in &server.log {
            match (iface, name) {
                ("wl_compositor", "create_region") => {
                    regions.insert(msg.new_id().unwrap(), [false; 3]);
                }
                ("wl_region", "add" | "subtract") => {
                    let inside = |i: usize, point: i64| (0..i64::from(msg.int(i + 2))).contains(&(point - i64::from(msg.int(i))));
                    for (sample, x) in regions.get_mut(&id).unwrap().iter_mut().zip([1, 3, 6]) {
                        if inside(0, x) && inside(1, 1) {
                            *sample = name == "add";
                        }
                    }
                }
                ("wl_region", "destroy") => {
                    regions.remove(&id);
                }
                ("wl_surface", _) if id == surface && name == setter => pending = Some(regions[&msg.uint(0)]),
                ("wl_surface", "commit") if id == surface => committed = pending,
                _ => {}
            }
        }
        committed.expect("the window did not commit a region")
    }

    #[test]
    fn each_window_gets_the_region_it_set_while_two_launches_wait() {
        for setter in ["set_input_region", "set_opaque_region"] {
            let mut rig = opening_pair(&[b"one", b"two"]);
            let reg = rig.kinds[&23];
            let change = |name: &str, width| Msg::new(23, request(reg, name), vec![Arg::Int(0), Arg::Int(0), Arg::Int(width), Arg::Int(8)]);
            rig.down.send(change("add", 8));
            region_commit(&mut rig, 15, Some(21), setter);
            rig.down.send(change("subtract", 4));
            region_commit(&mut rig, 18, Some(22), setter);
            rig.down.send(change("add", 2));
            region_commit(&mut rig, 10, None, setter);
            rig.destroy(23);
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            assert_eq!(committed_region(&rig.srv1, 10, setter), [true, false, true], "{setter} on the visible window");
            assert!([15, 18].iter().all(|s| !rig.srv1.attached.contains_key(s)));
            activate(&mut rig, b"two", 18);
            assert_eq!(committed_region(&rig.srv1, 18, setter), [false, false, true], "{setter} on the second window");
            assert!(!rig.srv1.attached.contains_key(&15));
            rig.assert_deleted(&[]);
            activate(&mut rig, b"one", 15);
            assert_eq!(committed_region(&rig.srv1, 15, setter), [true; 3], "{setter} on the first window");
            rig.assert_deleted(&[23]);
        }
    }

    #[test]
    fn replay_never_releases_an_unused_buffer_that_took_an_old_id() {
        let mut rig = Rig::new(1);
        rig.destroy(13);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.assert_deleted(&[13]);
        rig.down.send(Msg::new(9, request(rig.kinds[&9], "create_buffer"), vec![Arg::NewId(13), Arg::Int(1024), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        assert!(rig.client.lost());
        rig.srv1 = Rig::connect(&mut rig.client, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        }
        assert!(!rig.srv1.attached.contains_key(&10));
        for id in [12, 11, 10] {
            rig.destroy(id);
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.assert_deleted(&[10, 11, 12]);
        assert!(rig.client.lost());
        rig.client.down.flush().unwrap();
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert!(!events.iter().any(|e| e.0 == 13 && e.2 == "release"), "released a buffer the program never used");
    }

    fn replace_buffer(rig: &mut Rig, id: u32, offset: i32) {
        rig.kinds.insert(id, rig.kinds[&13]);
        rig.down.send(Msg::new(9, request(rig.kinds[&9], "create_buffer"), vec![Arg::NewId(id), Arg::Int(offset), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
        rig.down.send(Msg::new(14, request(rig.kinds[&14], "attach"), vec![Arg::Object(id), Arg::Int(0), Arg::Int(0)]));
        rig.down.send(Msg::new(14, request(rig.kinds[&14], "commit"), vec![]));
    }

    fn expect_release(rig: &mut Rig) {
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert_eq!(events.iter().filter(|e| e.0 == 13 && e.2 == "release").count(), 1, "the program needs the new buffer back");
    }

    #[test]
    fn a_window_elsewhere_does_not_keep_the_buffer_that_reused_its_id() {
        let mut rig = Rig::new(2);
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut side = rig.replay_side(202, 8);
        rig.destroy(13);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        rig.assert_deleted(&[13]);
        replace_buffer(&mut rig, 13, 1024);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        assert_eq!(rig.srv1.attached.get(&14), Some(&13));
        rig.srv1.send(Msg::new(13, event(rig.kinds[&13], "release"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        expect_release(&mut rig);
    }

    #[test]
    fn a_restart_releases_a_replaced_buffer_even_if_its_id_was_on_another_window() {
        let mut rig = Rig::new(2);
        rig.destroy(13);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.assert_deleted(&[13]);
        replace_buffer(&mut rig, 13, 1024);
        replace_buffer(&mut rig, 18, 2048);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        assert_eq!(rig.srv1.attached.get(&14), Some(&18));
        assert!(rig.client.lost());
        rig.client.down.flush().unwrap();
        expect_release(&mut rig);
    }

    /// A new window's first picture can wait for its launch while the
    /// program goes on. The regions and buffers the waiting requests name
    /// must last until then: Chrome destroys a region as soon as it has set
    /// it, and gave the freed id to a buffer. `set_opaque_region` then named
    /// a `wl_buffer`, which app_server ends the program for. What the
    /// program makes meanwhile takes ids past the waiting frame callback's,
    /// which app_server refuses unless the gap is filled.
    #[test]
    fn a_waiting_picture_keeps_its_buffer_region_and_callback_ids() {
        let mut rig = Rig::new(1);
        let (comp, wm, pool, surf, xdg, tl, buf) = (rig.kinds[&3], rig.kinds[&5], rig.kinds[&9], rig.kinds[&10], rig.kinds[&11], rig.kinds[&12], rig.kinds[&13]);
        let reg = comp.requests[request(comp, "create_region") as usize].child_interface.unwrap();
        let callback = ifs::display().requests[0].child_interface.unwrap();
        rig.client.register_launch(b"launch".to_vec(), None).unwrap();
        // Surface 14 with its xdg_surface and toplevel, buffer 17, opaque
        // region 18, frame callback 19, and a region (20) made after them.
        rig.kinds.extend([(14, surf), (15, xdg), (16, tl), (17, buf), (18, reg), (19, callback), (20, reg)]);
        rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(14)]));
        rig.down.send(Msg::new(5, request(wm, "get_xdg_surface"), vec![Arg::NewId(15), Arg::Object(14)]));
        rig.down.send(Msg::new(15, request(xdg, "get_toplevel"), vec![Arg::NewId(16)]));
        rig.down.send(Msg::new(14, request(surf, "commit"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let serial = drain_down(&mut rig.down, &rig.kinds).iter().find(|e| e.0 == 15 && e.2 == "configure").unwrap().3.uint(0);
        rig.srv1.log.clear();

        let rect = |op: &str, w: i32| Msg::new(18, request(reg, op), vec![Arg::Int(0), Arg::Int(0), Arg::Int(w), Arg::Int(8)]);
        rig.down.send(Msg::new(15, request(xdg, "ack_configure"), vec![Arg::Uint(serial)]));
        rig.down.send(Msg::new(9, request(pool, "create_buffer"), vec![Arg::NewId(17), Arg::Int(0), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
        rig.down.send(Msg::new(3, request(comp, "create_region"), vec![Arg::NewId(18)]));
        rig.down.send(rect("add", 8));
        rig.down.send(Msg::new(14, request(surf, "attach"), vec![Arg::Object(17), Arg::Int(0), Arg::Int(0)]));
        rig.down.send(Msg::new(14, request(surf, "set_opaque_region"), vec![Arg::Object(18)]));
        // (A region changed after it was set leaves what was set as it is.)
        rig.down.send(rect("subtract", 4));
        rig.down.send(Msg::new(18, request(reg, "destroy"), vec![]));
        rig.down.send(Msg::new(14, request(surf, "frame"), vec![Arg::NewId(19)]));
        rig.down.send(Msg::new(14, request(surf, "commit"), vec![]));
        rig.down.send(Msg::new(17, request(buf, "destroy"), vec![]));
        rig.down.send(Msg::new(3, request(comp, "create_region"), vec![Arg::NewId(20)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        assert!(!rig.srv1.attached.contains_key(&14), "the first picture waits for the launch");
        let freed = |rig: &mut Rig| drain_down(&mut rig.down, &rig.kinds).iter().filter(|e| e.2 == "delete_id").map(|e| e.3.uint(0)).collect::<Vec<_>>();
        let early = freed(&mut rig);
        assert!(early.is_empty(), "the program was given back ids its waiting picture names: {early:?}");

        // The launch ends without naming this window.
        rig.client.shared.launches.clear();
        assert_eq!(rig.client.launch_timeout(), Some(Duration::ZERO), "the proxy would sleep with the picture waiting");
        rig.client.register_launch(b"later".to_vec(), None).unwrap();
        assert_eq!(rig.client.launch_timeout(), Some(Duration::ZERO), "the later launch cannot claim this window");
        for _ in 0..2 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        }
        let sent: Vec<_> = rig.srv1.log.iter().filter(|(id, ..)| [14, 17, 18].contains(id)).map(|&(id, _, name, _)| (id, name)).collect();
        assert_eq!(sent, [(18, "add"), (14, "attach"), (14, "set_opaque_region"), (18, "subtract"), (18, "destroy"), (14, "frame"), (14, "commit"), (17, "destroy")]);
        assert_eq!(freed(&mut rig), [18, 17], "the program gets both ids back, and keeps the callback's");
    }

    fn flush_and_read(client: &mut Client, down_peer: &mut Conn, servers: &mut [&mut FakeServer]) {
        down_peer.flush().unwrap();
        let _ = client.down.fill();
        client.read_client().unwrap();
        if let Some(u) = client.up.as_mut() {
            let _ = u.flush();
        }
        for s in &mut client.sides {
            if let Some(u) = s.up.as_mut() {
                let _ = u.flush();
            }
        }
        for srv in servers.iter_mut() {
            srv.step();
        }
        if let Some(u) = client.up.as_mut() {
            let _ = u.fill();
        }
        client.read_server().unwrap();
        for i in (0..client.sides.len()).rev() {
            if client.sides[i].phase == Phase::Globals {
                client.refresh_avoid(i);
            }
            if let Some(u) = client.sides[i].up.as_mut() {
                let _ = u.fill();
            }
            client.sides[i].read_server().unwrap();
        }
        client.settle();
        if let Some(u) = client.up.as_mut() {
            let _ = u.flush();
        }
        for s in &mut client.sides {
            if let Some(u) = s.up.as_mut() {
                let _ = u.flush();
            }
        }
        client.down.flush().unwrap();
    }

    fn drain_down(down_peer: &mut Conn, kinds: &HashMap<u32, &'static Interface>) -> Vec<(u32, &'static str, &'static str, Msg)> {
        let _ = down_peer.fill();
        let mut out = Vec::new();
        while let Ok(Some((id, op, len))) = down_peer.peek() {
            let body = down_peer.inbuf[8..len].to_vec();
            down_peer.inbuf.drain(..len);
            let iface = *kinds.get(&id).unwrap_or_else(|| panic!("down event for unknown id {id}"));
            let desc = &iface.events[op as usize];
            let msg = decode(id, op, &body, desc.signature, &mut down_peer.infds).expect("decode down event");
            out.push((id, iface.name, desc.name, msg));
        }
        out
    }

    struct Rig {
        client: Client,
        down: Conn,
        srv1: FakeServer,
        kinds: HashMap<u32, &'static Interface>,
    }

    impl Rig {
        /// Program connected to `srv1` with registry(2), compositor(3), shm(4),
        /// xdg_wm_base(5), seat(6), pointer(7), keyboard(8), and `n` toplevel
        /// windows whose surfaces/xdg/toplevels start at 10, 20, 30, ...
        fn new(windows: u32) -> Rig {
            let (down_a, down_b) = UnixStream::pair().unwrap();
            let (up1_a, up1_b) = UnixStream::pair().unwrap();
            let mut down = Conn::new(down_b).unwrap();
            let mut srv1 = FakeServer::new(up1_b);
            let mut client = Client::new(Conn::new(down_a).unwrap(), 5000, 1000);
            client.connected(Conn::new(up1_a).unwrap());
            client.up.as_mut().unwrap().flush().unwrap();
            srv1.accept_hello(101);
            client.up.as_mut().unwrap().fill().unwrap();
            client.read_server().unwrap();
            assert_eq!(client.phase, Phase::Live);

            let disp = ifs::display();
            let reg_if = disp.requests[1].child_interface.unwrap();
            let comp_if = ifs::global(b"wl_compositor").unwrap();
            let shm_if = ifs::global(b"wl_shm").unwrap();
            let wm_if = ifs::global(b"xdg_wm_base").unwrap();
            let seat_if = ifs::global(b"wl_seat").unwrap();
            let ptr_if = seat_if.requests[request(seat_if, "get_pointer") as usize].child_interface.unwrap();
            let kbd_if = seat_if.requests[request(seat_if, "get_keyboard") as usize].child_interface.unwrap();
            let surf_if = comp_if.requests[request(comp_if, "create_surface") as usize].child_interface.unwrap();
            let xdg_if = wm_if.requests[request(wm_if, "get_xdg_surface") as usize].child_interface.unwrap();
            let tl_if = xdg_if.requests[request(xdg_if, "get_toplevel") as usize].child_interface.unwrap();
            let pool_if = shm_if.requests[request(shm_if, "create_pool") as usize].child_interface.unwrap();
            let buf_if = pool_if.requests[request(pool_if, "create_buffer") as usize].child_interface.unwrap();
            let cb_if = disp.requests[0].child_interface.unwrap();

            let mut kinds = HashMap::new();
            kinds.insert(1, disp);
            kinds.insert(2, reg_if);
            kinds.insert(3, comp_if);
            kinds.insert(4, shm_if);
            kinds.insert(5, wm_if);
            kinds.insert(6, seat_if);
            kinds.insert(7, ptr_if);
            kinds.insert(8, kbd_if);

            down.send(Msg::new(1, request(disp, "get_registry"), vec![Arg::NewId(2)]));
            flush_and_read(&mut client, &mut down, &mut [&mut srv1]);
            let _ = drain_down(&mut down, &kinds);

            down.send(Msg::new(2, request(reg_if, "bind"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
            down.send(Msg::new(2, request(reg_if, "bind"), vec![Arg::Uint(2), Arg::Str(Some(b"wl_shm".to_vec())), Arg::Uint(1), Arg::NewId(4)]));
            down.send(Msg::new(2, request(reg_if, "bind"), vec![Arg::Uint(3), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2), Arg::NewId(5)]));
            down.send(Msg::new(2, request(reg_if, "bind"), vec![Arg::Uint(4), Arg::Str(Some(b"wl_seat".to_vec())), Arg::Uint(7), Arg::NewId(6)]));
            down.send(Msg::new(6, request(seat_if, "get_pointer"), vec![Arg::NewId(7)]));
            down.send(Msg::new(6, request(seat_if, "get_keyboard"), vec![Arg::NewId(8)]));
            // Pool(9) for initial buffers.
            down.send(Msg::new(4, request(shm_if, "create_pool"), vec![Arg::NewId(9), Arg::Fd(dummy_fd()), Arg::Int(4096)]));
            kinds.insert(9, pool_if);

            let mut next_id = 10u32;
            for w in 0..windows {
                let s = next_id;
                let x = next_id + 1;
                let t = next_id + 2;
                let b = next_id + 3;
                next_id += 4;
                kinds.insert(s, surf_if);
                kinds.insert(x, xdg_if);
                kinds.insert(t, tl_if);
                kinds.insert(b, buf_if);
                down.send(Msg::new(3, request(comp_if, "create_surface"), vec![Arg::NewId(s)]));
                down.send(Msg::new(5, request(wm_if, "get_xdg_surface"), vec![Arg::NewId(x), Arg::Object(s)]));
                down.send(Msg::new(x, request(xdg_if, "get_toplevel"), vec![Arg::NewId(t)]));
                down.send(Msg::new(t, request(tl_if, "set_title"), vec![Arg::Str(Some(format!("win-{w}").into_bytes()))]));
                down.send(Msg::new(s, request(surf_if, "commit"), vec![]));
                flush_and_read(&mut client, &mut down, &mut [&mut srv1]);
                let evs = drain_down(&mut down, &kinds);
                let cfg_serial = evs.iter().find(|e| e.0 == x && e.2 == "configure").expect("initial configure").3.uint(0);
                down.send(Msg::new(x, request(xdg_if, "ack_configure"), vec![Arg::Uint(cfg_serial)]));
                down.send(Msg::new(9, request(pool_if, "create_buffer"), vec![Arg::NewId(b), Arg::Int(0), Arg::Int(16), Arg::Int(16), Arg::Int(64), Arg::Uint(0)]));
                down.send(Msg::new(s, request(surf_if, "attach"), vec![Arg::Object(b), Arg::Int(0), Arg::Int(0)]));
                down.send(Msg::new(s, request(surf_if, "commit"), vec![]));
                flush_and_read(&mut client, &mut down, &mut [&mut srv1]);
                let _ = drain_down(&mut down, &kinds);
            }
            let _ = cb_if;
            srv1.log.clear();
            Rig { client, down, srv1, kinds }
        }

        fn connect_side(&mut self, side_idx: usize, server_pid: i32) -> FakeServer {
            Self::connect(&mut self.client.sides[side_idx], server_pid)
        }

        fn connect(client: &mut Client, server_pid: i32) -> FakeServer {
            let (up_a, up_b) = UnixStream::pair().unwrap();
            let mut srv = FakeServer::new(up_b);
            client.connected(Conn::new(up_a).unwrap());
            client.up.as_mut().unwrap().flush().unwrap();
            srv.accept_hello(server_pid);
            srv
        }

        fn replay_side(&mut self, pid: i32, shortcuts_global: u32) -> FakeServer {
            let mut side = self.connect_side(0, pid);
            side.globals.iter_mut().find(|g| g.1 == SHORTCUTS).unwrap().0 = shortcuts_global;
            self.finish_replay(&mut side);
            side
        }

        fn finish_replay(&mut self, side: &mut FakeServer) {
            for _ in 0..6 {
                flush_and_read(&mut self.client, &mut self.down, &mut [&mut self.srv1, side]);
            }
            assert_eq!(self.client.sides[0].phase, Phase::Live);
        }

        fn bind_shortcuts(&mut self, id: u32) {
            self.bind_shortcuts_at(8, id);
        }

        fn bind_shortcuts_at(&mut self, name: u32, id: u32) {
            self.kinds.insert(id, ifs::global(SHORTCUTS).unwrap());
            self.down.send(Msg::new(2, request(self.kinds[&2], "bind"), vec![Arg::Uint(name), Arg::Str(Some(SHORTCUTS.to_vec())), Arg::Uint(1), Arg::NewId(id)]));
        }

        fn inhibit(&mut self, manager: u32, id: u32, surface: u32) {
            self.inhibit_on(manager, id, surface, 6);
        }

        fn inhibit_on(&mut self, manager: u32, id: u32, surface: u32, seat: u32) {
            let iface = self.kinds[&manager];
            let op = request(iface, "inhibit_shortcuts");
            self.kinds.insert(id, iface.requests[op as usize].child_interface.unwrap());
            self.down.send(Msg::new(manager, op, vec![Arg::NewId(id), Arg::Object(surface), Arg::Object(seat)]));
        }

        fn destroy(&mut self, id: u32) {
            self.down.send(Msg::new(id, request(self.kinds[&id], "destroy"), vec![]));
        }

        fn assert_deleted(&mut self, expected: &[u32]) {
            let mut ids: Vec<_> = drain_down(&mut self.down, &self.kinds).iter().filter(|e| e.2 == "delete_id").map(|e| e.3.uint(0)).collect();
            ids.sort_unstable();
            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn shortcut_inhibitors_follow_each_surface_when_the_manager_predates_the_split() {
        let mut rig = Rig::new(2);
        rig.bind_shortcuts(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
        // Both requests arrive while the window is moving. The seat is shared.
        rig.inhibit(18, 19, 14);
        rig.inhibit(18, 20, 10);
        let mut side = rig.replay_side(202, 41);
        let local = rig.srv1.shortcut_request();
        assert_eq!((local.id, local.uint(0), local.uint(1), local.uint(2)), (18, 20, 10, 6));
        let moved = side.shortcut_request();
        let (manager, inhibitor) = (moved.id, moved.uint(0));

        // Destroying the manager leaves both inhibitors alive.
        rig.destroy(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        rig.assert_deleted(&[18]);
        assert!(!side.objs.contains_key(&manager) && !rig.srv1.objs.contains_key(&18));
        for name in ["active", "inactive"] {
            side.send(Msg::new(inhibitor, event(rig.kinds[&19], name), vec![]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert_eq!(events.iter().map(|e| (e.0, e.2)).collect::<Vec<_>>(), [(19, "active"), (19, "inactive")]);

        rig.destroy(19);
        rig.destroy(20);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        rig.assert_deleted(&[19, 20]);
        assert!(!side.objs.contains_key(&inhibitor) && !rig.srv1.objs.contains_key(&20));
    }

    fn check_main_reconnect(close_side: bool) {
        let mut rig = Rig::new(2);
        rig.bind_shortcuts(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut side = rig.replay_side(202, 41);

        // The program uses ids 19 through 23 only on the side. Even if
        // it closes that window, it can still ask for id 24 next.
        rig.inhibit(18, 19, 14);
        for id in 20..=23 {
            rig.kinds.insert(id, Client::callback_iface());
            rig.down.send(Msg::new(14, request(rig.kinds[&14], "frame"), vec![Arg::NewId(id)]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        side.shortcut_request();
        assert_eq!(side.log.iter().filter(|e| e.2 == "frame").count(), 4);
        if close_side {
            for id in [16, 15, 14] {
                rig.destroy(id);
            }
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            assert!(rig.client.sides.is_empty());
        }
        let _ = drain_down(&mut rig.down, &rig.kinds);

        assert!(rig.client.lost());
        rig.srv1 = Rig::connect(&mut rig.client, 303);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        }
        rig.kinds.insert(24, Client::callback_iface());
        rig.down.send(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(24)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        let done: Vec<_> = events.iter().filter(|e| e.2 == "done").map(|e| e.0).collect();
        let freed: Vec<_> = events.iter().filter(|e| e.2 == "delete_id").map(|e| e.3.uint(0)).collect();
        assert_eq!(done, [24]);
        assert_eq!(freed, [24]);
    }

    #[test]
    fn main_reconnect_fills_gaps_while_a_side_is_live() {
        check_main_reconnect(false);
    }

    #[test]
    fn main_reconnect_fills_gaps_after_the_last_side_closes() {
        check_main_reconnect(true);
    }

    #[test]
    fn shortcut_inhibitor_from_a_late_manager_bind_follows_the_window_home() {
        let mut rig = Rig::new(2);
        let screen = Some(PathBuf::from("/screen-b"));
        rig.client.split(14, screen.clone()).unwrap();
        let mut side = rig.replay_side(202, 41);
        rig.bind_shortcuts(18);
        rig.inhibit(18, 19, 14);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);

        let other = Some(PathBuf::from("/screen-c"));
        let surface = side.shortcut_request().uint(1);
        rig.client.move_window(surface, &|away| *away == screen, other.clone()).unwrap();
        let mut next = rig.replay_side(303, 57);
        let surface = next.shortcut_request().uint(1);
        rig.destroy(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut next]);
        rig.assert_deleted(&[18]);

        // The window returns on its own connection. A temporary manager
        // recreates the inhibitor, which still answers to the original id.
        rig.client.move_window(surface, &|away| *away == other, None).unwrap();
        let mut home = rig.replay_side(101, 8);
        let msg = home.shortcut_request();
        assert!(!home.objs.contains_key(&msg.id));
        home.send(Msg::new(msg.uint(0), event(rig.kinds[&19], "active"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut home]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert!(events.iter().any(|e| e.0 == 19 && e.2 == "active"));
        assert!(!events.iter().any(|e| e.2 == "delete_id"));
        assert!(!rig.srv1.log.iter().any(|e| e.2 == "inhibit_shortcuts"));
        // The program destroys its inhibitor after the last side surface.
        for id in [16, 15, 14, 19] {
            rig.destroy(id);
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.assert_deleted(&[14, 15, 16, 19]);
    }

    #[test]
    fn a_touch_screen_found_after_two_restarts_still_reaches_the_window() {
        let mut rig = Rig::new(2);
        let seat = rig.kinds[&6];
        let get = request(seat, "get_touch");
        rig.kinds.insert(18, seat.requests[get as usize].child_interface.unwrap());
        rig.srv1.send(Msg::new(6, event(seat, "capabilities"), vec![Arg::Uint(7)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.down.send(Msg::new(6, get, vec![Arg::NewId(18)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
        let first = rig.replay_side(202, 41);
        assert!(!first.log.iter().any(|e| e.2 == "get_touch"));
        assert!(rig.client.sides[0].lost());
        let mut second = rig.replay_side(303, 41);
        assert!(!second.log.iter().any(|e| e.2 == "get_touch"));
        let seat_id = second.log.iter().find(|e| e.2 == "bind" && e.3.str(1) == b"wl_seat").unwrap().3.new_id().unwrap();
        second.send(Msg::new(seat_id, event(seat, "capabilities"), vec![Arg::Uint(7)]));
        for _ in 0..2 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut second]);
        }
        assert_eq!(second.log.iter().filter(|e| e.0 == seat_id && e.2 == "get_touch").count(), 1);
    }

    #[test]
    fn a_new_shortcut_manager_on_the_main_screen_binds_on_the_windows_screen() {
        replace_manager(true);
    }

    #[test]
    fn a_replaced_shortcut_manager_on_the_windows_screen_retires_the_old_name() {
        replace_manager(false);
    }

    fn replace_manager(main: bool) {
        let mut rig = Rig::new(2);
        rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut side = rig.replay_side(202, 41);
        let _ = drain_down(&mut rig.down, &rig.kinds);
        let server = if main { &mut rig.srv1 } else { &mut side };
        let reg = rig.kinds[&2];
        let registry = server.objs.iter().find(|(_, iface)| iface.name == "wl_registry").map(|(&id, _)| id).unwrap();
        let old = std::mem::replace(&mut server.globals.iter_mut().find(|g| g.1 == SHORTCUTS).unwrap().0, 52);
        server.send(Msg::new(registry, event(reg, "global_remove"), vec![Arg::Uint(old)]));
        if !main {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
            rig.bind_shortcuts(18);
            rig.inhibit(18, 19, 14);
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
            assert!(!side.log.iter().any(|e| e.2 == "inhibit_shortcuts" || (e.2 == "bind" && e.3.str(1) == SHORTCUTS)));
        }
        let server = if main { &mut rig.srv1 } else { &mut side };
        server.send(Msg::new(registry, event(reg, "global"), vec![Arg::Uint(52), Arg::Str(Some(SHORTCUTS.to_vec())), Arg::Uint(1)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        if main {
            let advertised = events.iter().find(|e| e.2 == "global" && e.3.str(1) == SHORTCUTS).unwrap().3.uint(0);
            rig.bind_shortcuts_at(advertised, 18);
            rig.inhibit(18, 19, 14);
        } else {
            assert!(!events.iter().any(|e| matches!(e.2, "global" | "global_remove")));
        }
        // Read the new requests or the ones resumed by the announcement.
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        side.shortcut_request();
        assert!(rig.client.sides[0].lost());
        rig.replay_side(303, 61).shortcut_request();
    }

    #[test]
    fn a_new_seat_after_a_reload_uses_the_version_on_the_windows_screen() {
        let mut rig = Rig::new(2);
        rig.bind_shortcuts(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
        let connect = |rig: &mut Rig, pid, version| {
            let mut side = rig.connect_side(0, pid);
            *side.globals.iter_mut().find(|g| g.1 == b"wl_seat").unwrap() = (42, b"wl_seat", version);
            rig.finish_replay(&mut side);
            side
        };
        let mut side = connect(&mut rig, 202, 9);
        assert!(rig.client.lost());
        rig.srv1 = Rig::connect(&mut rig.client, 303);
        rig.srv1.globals.iter_mut().find(|g| g.1 == b"wl_seat").unwrap().2 = 9;
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        }
        rig.kinds.insert(19, rig.kinds[&6]);
        rig.down.send(Msg::new(2, request(rig.kinds[&2], "bind"), vec![Arg::Uint(4), Arg::Str(Some(b"wl_seat".to_vec())), Arg::Uint(9), Arg::NewId(19)]));
        rig.inhibit_on(18, 20, 14, 19);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        let bound = |server: &FakeServer, version| server.log.iter().find(|e| e.2 == "bind" && e.3.uint(0) == 42 && e.3.str(1) == b"wl_seat" && e.3.uint(2) == version).and_then(|e| e.3.new_id());
        assert_eq!(bound(&side, 9), Some(side.shortcut_request().uint(2)));
        assert!(rig.client.sides[0].lost());
        let side = connect(&mut rig, 404, 9);
        assert_eq!(bound(&side, 9), Some(side.shortcut_request().uint(2)));

        // The original seat still works on v7. The new one can't be replayed there.
        assert!(rig.client.sides[0].lost());
        let side = connect(&mut rig, 505, 7);
        assert_eq!(bound(&side, 9), None);
        assert!(!side.log.iter().any(|e| e.2 == "inhibit_shortcuts"));
        // The window kept its inhibitor. The seat can bind at v9 again.
        assert!(rig.client.sides[0].lost());
        let back = connect(&mut rig, 606, 9);
        assert_eq!(bound(&back, 9), Some(back.shortcut_request().uint(2)));
        assert!(rig.client.sides[0].lost());
        let mut side = connect(&mut rig, 707, 7);
        rig.destroy(20);
        rig.inhibit(18, 21, 14);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        assert_eq!(bound(&side, 7), Some(side.shortcut_request().uint(2)));
    }

    #[test]
    fn shortcut_inhibition_returns_after_a_screen_without_the_manager() {
        for bind_away in [false, true] {
            let mut rig = Rig::new(2);
            let screen = Some(PathBuf::from("/screen-b"));
            if !bind_away {
                rig.bind_shortcuts(18);
                rig.inhibit(18, 19, 14);
                flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
                rig.srv1.send(Msg::new(19, event(rig.kinds[&19], "active"), vec![]));
                flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            }
            rig.client.split(14, screen.clone()).unwrap();
            let mut away = rig.connect_side(0, 202);
            away.globals.retain(|g| g.1 != SHORTCUTS);
            rig.finish_replay(&mut away);
            if bind_away {
                rig.bind_shortcuts(18);
                rig.inhibit(18, 19, 14);
                // The inhibitor outlives even a manager bound here.
                rig.destroy(18);
                flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut away]);
            }
            assert!(!away.log.iter().any(|e| e.2 == "inhibit_shortcuts" || (e.2 == "bind" && e.3.str(1) == SHORTCUTS)));
            let events = drain_down(&mut rig.down, &rig.kinds);
            let told: Vec<_> = events.iter().filter(|e| e.0 == 19).map(|e| e.2).collect();
            if bind_away {
                assert!(told.is_empty());
                assert_eq!(events.iter().filter(|e| e.2 == "delete_id").map(|e| e.3.uint(0)).collect::<Vec<_>>(), [18]);
            } else {
                assert_eq!(told, ["active", "inactive"]);
            }
            let surface = rig.client.sides[0].xlate.as_ref().unwrap().up_id(14).unwrap();
            rig.client.move_window(surface, &|away| *away == screen, None).unwrap();
            let mut home = rig.replay_side(101, 41);
            let inhibitor = home.shortcut_request().uint(0);
            home.send(Msg::new(inhibitor, event(rig.kinds[&19], "active"), vec![]));
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut home]);
            let events = drain_down(&mut rig.down, &rig.kinds);
            assert_eq!(events.iter().filter(|e| e.0 == 19).map(|e| e.2).collect::<Vec<_>>(), ["active"]);
            assert!(!events.iter().any(|e| matches!(e.2, "global" | "global_remove" | "delete_id")));
        }
    }

    #[test]
    fn a_fresh_shortcut_manager_works_after_the_old_one_was_destroyed_away() {
        let mut rig = Rig::new(2);
        let screen = Some(PathBuf::from("/screen-b"));
        rig.bind_shortcuts(18);
        rig.inhibit(18, 19, 14);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(14, screen.clone()).unwrap();
        let mut away = rig.connect_side(0, 202);
        away.globals.retain(|g| g.1 != SHORTCUTS);
        rig.finish_replay(&mut away);
        rig.destroy(19);
        rig.destroy(18);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut away]);
        rig.assert_deleted(&[18, 19]);
        let surface = rig.client.sides[0].xlate.as_ref().unwrap().up_id(14).unwrap();
        rig.client.move_window(surface, &|away| *away == screen, None).unwrap();
        let mut home = rig.replay_side(101, 41);
        assert!(!home.log.iter().any(|e| e.2 == "inhibit_shortcuts"));
        rig.bind_shortcuts(18);
        rig.inhibit(18, 19, 14);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut home]);
        home.shortcut_request();
    }

    #[test]
    fn only_an_active_inhibitor_needs_an_inactive_event_when_it_ends() {
        for (zombify, inactive) in [(true, false), (false, false), (true, true)] {
            let mut rig = Rig::new(2);
            rig.bind_shortcuts(18);
            rig.inhibit(18, 19, 14);
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
            let mut side = rig.replay_side(202, 41);
            let id = side.shortcut_request().uint(0);
            side.send(Msg::new(id, event(rig.kinds[&19], "active"), vec![]));
            if inactive {
                side.send(Msg::new(id, event(rig.kinds[&19], "inactive"), vec![]));
            }
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
            if zombify {
                rig.client.sides[0].zombify(19);
                rig.client.deliver();
            } else {
                rig.client.end_side(0, true);
            }
            rig.client.down.flush().unwrap();
            let events = drain_down(&mut rig.down, &rig.kinds);
            assert_eq!(events.iter().filter(|e| e.0 == 19).map(|e| e.2).collect::<Vec<_>>(), ["active", "inactive"]);
        }
    }

    #[test]
    fn shortcut_inhibition_survives_releasing_the_seat_and_reusing_its_id() {
        for reuse in [false, true] {
            let mut rig = Rig::new(2);
            rig.bind_shortcuts(18);
            rig.kinds.insert(19, rig.kinds[&6]);
            rig.down.send(Msg::new(2, request(rig.kinds[&2], "bind"), vec![Arg::Uint(4), Arg::Str(Some(b"wl_seat".to_vec())), Arg::Uint(7), Arg::NewId(19)]));
            rig.inhibit_on(18, 20, 14, 19);
            rig.down.send(Msg::new(19, request(rig.kinds[&19], "release"), vec![]));
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            rig.assert_deleted(&[19]);
            if reuse {
                rig.bind_shortcuts(19);
                flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
            }
            rig.client.split(14, Some(PathBuf::from("/screen-b"))).unwrap();
            let mut side = rig.connect_side(0, 202);
            side.globals.iter_mut().find(|g| g.1 == b"wl_seat").unwrap().0 = 42;
            rig.finish_replay(&mut side);
            let mut asks = side.log.iter().enumerate().filter(|(_, e)| e.2 == "inhibit_shortcuts");
            let (at, ask) = asks.next().expect("inhibition on the new screen");
            assert!(asks.next().is_none());
            let seat = ask.3.uint(2);
            assert!(side.log[..at].iter().any(|e| e.2 == "bind" && e.3.uint(0) == 42 && e.3.str(1) == b"wl_seat" && e.3.uint(2) == 7 && e.3.new_id() == Some(seat)));
            assert!(side.log[at + 1..].iter().any(|e| (e.0, e.1, e.2) == (seat, "wl_seat", "release")));
            assert_ne!(rig.client.sides[0].xlate.as_ref().unwrap().up_id(6), Some(seat));
            side.send(Msg::new(ask.3.uint(0), event(rig.kinds[&20], "active"), vec![]));
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
            let events = drain_down(&mut rig.down, &rig.kinds);
            assert!(events.iter().any(|e| (e.0, e.2) == (20, "active")));
            assert!(!events.iter().any(|e| e.2 == "delete_id"));
        }
    }

    #[test]
    fn shortcut_inhibitor_failures_stay_on_their_own_connections() {
        let mut rig = Rig::new(3);
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        rig.client.split(14, Some(PathBuf::from("/screen-c"))).unwrap();
        let mut side = rig.connect_side(0, 202);
        let mut missing = rig.connect_side(1, 303);
        missing.globals.retain(|g| g.1 != SHORTCUTS);
        rig.bind_shortcuts(22);
        rig.inhibit(22, 23, 10);
        rig.inhibit(22, 24, 14);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side, &mut missing]);
        }
        assert!(!missing.log.iter().any(|e| e.2 == "inhibit_shortcuts" || (e.2 == "bind" && e.3.str(1) == SHORTCUTS)));
        let manager = side.shortcut_request().id;
        // A duplicate request is a protocol error. The proxy retries this
        // window at home and closes only that window if the error repeats.
        rig.inhibit(22, 25, 10);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side, &mut missing]);
        let error = |id| Msg::new(1, event(ifs::display(), "error"), vec![Arg::Object(id), Arg::Uint(0), Arg::Str(Some(b"already inhibited".to_vec()))]);
        side.send(error(manager));
        drop(side);
        crate::step(&mut rig.client, 0, &[0, libc::POLLIN | libc::POLLHUP, 0]).unwrap();
        let mut home = rig.replay_side(101, 8);
        let requests: Vec<_> = home.log.iter().filter(|e| e.2 == "inhibit_shortcuts").collect();
        assert_eq!(requests.len(), 2);
        home.send(error(requests[0].0));
        drop(home);
        crate::step(&mut rig.client, 0, &[0, libc::POLLIN | libc::POLLHUP, 0]).unwrap();
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert_eq!(events.iter().filter(|e| e.2 == "close").map(|e| e.0).collect::<Vec<_>>(), [12]);
        assert!(!events.iter().any(|e| matches!(e.2, "error" | "delete_id")));

        for id in [23, 24, 25] {
            rig.destroy(id);
        }
        rig.inhibit(22, 26, 18);
        rig.destroy(22);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut missing]);
        rig.assert_deleted(&[22, 23, 24, 25]);
        assert_eq!(rig.srv1.shortcut_request().uint(0), 26);
    }

    #[test]
    fn split_replays_one_window_and_isolates_requests() {
        let mut rig = Rig::new(2);
        // Window 0: surface=10, xdg=11, toplevel=12, buffer=13.
        // Window 1: surface=14, xdg=15, toplevel=16, buffer=17.
        let comp_if = ifs::global(b"wl_compositor").unwrap();
        let surf_if = comp_if.requests[request(comp_if, "create_surface") as usize].child_interface.unwrap();
        let regn_if = comp_if.requests[request(comp_if, "create_region") as usize].child_interface.unwrap();
        let cb_if = ifs::display().requests[0].child_interface.unwrap();

        // Pending frame callback (18) on W0 before split: app_server may fire
        // it AFTER the gate returns (just as Smithay fires queued
        // wp_presentation_feedback on the next frame); it must be decoded and
        // dropped rather than closing the program with "unknown object".
        rig.kinds.insert(18, cb_if);
        rig.down.send(Msg::new(10, request(surf_if, "frame"), vec![Arg::NewId(18)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let _ = drain_down(&mut rig.down, &rig.kinds);
        rig.srv1.log.clear();

        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        assert_eq!(rig.client.sides.len(), 1);
        assert_eq!(rig.client.gates, 1);

        // Program queues a commit on W1 while the gate is out and side is still
        // connecting: it must wait, not be sent early.
        rig.down.send(Msg::new(14, request(surf_if, "commit"), vec![]));
        rig.down.flush().unwrap();
        rig.client.down.fill().unwrap();
        rig.client.read_client().unwrap();
        assert_eq!(rig.client.held_back(), 1, "requests must wait while gate/replay is pending");

        // Flush srv1: must receive W0 destroys newest-first (toplevel, xdg, surface)
        // followed by a sync gate, and must NOT forward W0's buffer release to
        // the program while side still holds buffer 13.
        rig.client.up.as_mut().unwrap().flush().unwrap();
        rig.srv1.step();
        let names: Vec<(&str, &str)> = rig.srv1.log.iter().map(|e| (e.1, e.2)).collect();
        let d_tl = names.iter().position(|&n| n == ("xdg_toplevel", "destroy")).expect("toplevel destroy");
        let d_xdg = names.iter().position(|&n| n == ("xdg_surface", "destroy")).expect("xdg destroy");
        let d_surf = names.iter().position(|&n| n == ("wl_surface", "destroy")).expect("surface destroy");
        let d_sync = names.iter().position(|&n| n == ("wl_display", "sync")).expect("gate sync");
        assert!(d_tl < d_xdg && d_xdg < d_surf && d_surf < d_sync, "destroys must be newest-first before gate: {names:?}");

        // Connect side to srv2 and step replay through Globals -> Configure -> Live.
        let mut srv2 = rig.connect_side(0, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        assert_eq!(rig.client.sides[0].phase, Phase::Live);
        assert_eq!(rig.client.gates, 0);
        assert_eq!(rig.client.held_back(), 0, "queued request must drain once both are live");

        // Program must NOT have received a spurious wl_buffer.release for W0's buffer 13.
        let down_evs = drain_down(&mut rig.down, &rig.kinds);
        assert!(!down_evs.iter().any(|e| e.0 == 13 && e.2 == "release"), "srv1's release of moved buffer 13 must be suppressed while side holds it");
        // Program WAS told frame callback 18 is done at the split; now srv1
        // fires callback 18 late (after gate_done) + delete_id(18): must NOT
        // error, must NOT send a second `done`, and MUST forward delete_id(18).
        assert!(down_evs.iter().any(|e| e.0 == 18 && e.2 == "done"), "split must end pending frame callback");
        let disp = ifs::display();
        rig.srv1.send(Msg::new(18, event(cb_if, "done"), vec![Arg::Uint(999)]));
        rig.srv1.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(18)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let late_evs = drain_down(&mut rig.down, &rig.kinds);
        assert!(!late_evs.iter().any(|e| e.0 == 18 && e.2 == "done"), "late done from srv1 must be dropped");
        assert!(late_evs.iter().any(|e| e.1 == "wl_display" && e.2 == "delete_id" && e.3.uint(0) == 18), "late delete_id from srv1 must free id 18 for the program");

        // srv2 must have received W0's surface, toplevel, initial commit, ack_configure,
        // shm buffer recreated from recipe, attach, and content commit (with dense ids from 2).
        assert!(srv2.log.iter().any(|e| e.1 == "wl_compositor" && e.2 == "create_surface"));
        assert!(srv2.log.iter().any(|e| e.1 == "xdg_surface" && e.2 == "ack_configure"));
        assert!(srv2.log.iter().any(|e| e.1 == "wl_shm_pool" && e.2 == "create_buffer"));
        assert!(srv2.log.iter().any(|e| e.1 == "wl_surface" && e.2 == "attach"));
        assert!(srv2.max_id < 30, "side must use dense translated ids, got max_id={}", srv2.max_id);

        // Now send a commit on W0 (surface 10 -> srv2 only) and W1 (surface 14 -> srv1 only).
        rig.srv1.log.clear();
        srv2.log.clear();
        rig.down.send(Msg::new(10, request(surf_if, "commit"), vec![]));
        rig.down.send(Msg::new(14, request(surf_if, "commit"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        assert_eq!(rig.srv1.log.iter().filter(|e| e.1 == "wl_surface" && e.2 == "commit").count(), 1);
        assert_eq!(srv2.log.iter().filter(|e| e.1 == "wl_surface" && e.2 == "commit").count(), 1);

        // Allocate two ids (19, 20) ONLY on the side (frame callbacks on W0)
        // to create an id gap above main's highest_up, then create a shared
        // wl_region@21: main must fill the gap (19, 20) before sending 21 so
        // libwayland does not reject 21, and destroying 21 must deliver
        // exactly ONE delete_id to the program.
        rig.srv1.log.clear();
        srv2.log.clear();
        rig.kinds.insert(19, cb_if);
        rig.kinds.insert(20, cb_if);
        rig.kinds.insert(21, regn_if);
        rig.down.send(Msg::new(10, request(surf_if, "frame"), vec![Arg::NewId(19)]));
        rig.down.send(Msg::new(10, request(surf_if, "frame"), vec![Arg::NewId(20)]));
        rig.down.send(Msg::new(3, request(comp_if, "create_region"), vec![Arg::NewId(21)]));
        rig.down.send(Msg::new(21, request(regn_if, "destroy"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        assert!(rig.srv1.log.iter().any(|e| e.1 == "wl_compositor" && e.2 == "create_region"));
        assert!(srv2.log.iter().any(|e| e.1 == "wl_compositor" && e.2 == "create_region"));
        let down_evs = drain_down(&mut rig.down, &rig.kinds);
        let dels = down_evs.iter().filter(|e| e.1 == "wl_display" && e.2 == "delete_id" && e.3.uint(0) == 21).count();
        assert_eq!(dels, 1, "program must receive exactly one delete_id for shared wl_region");
    }

    #[test]
    fn late_buffer_brought_on_first_attach_and_popup_transferred_to_side() {
        let mut rig = Rig::new(2);
        let comp_if = ifs::global(b"wl_compositor").unwrap();
        let shm_if = ifs::global(b"wl_shm").unwrap();
        let wm_if = ifs::global(b"xdg_wm_base").unwrap();
        let pool_if = shm_if.requests[request(shm_if, "create_pool") as usize].child_interface.unwrap();
        let buf_if = pool_if.requests[request(pool_if, "create_buffer") as usize].child_interface.unwrap();
        let surf_if = comp_if.requests[request(comp_if, "create_surface") as usize].child_interface.unwrap();
        let xdg_if = wm_if.requests[request(wm_if, "get_xdg_surface") as usize].child_interface.unwrap();
        let pos_if = wm_if.requests[request(wm_if, "create_positioner") as usize].child_interface.unwrap();
        let pop_if = xdg_if.requests[request(xdg_if, "get_popup") as usize].child_interface.unwrap();

        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut srv2 = rig.connect_side(0, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        rig.srv1.log.clear();
        srv2.log.clear();

        // New buffer 18 created after split: must exist only on srv1 until attached to W0.
        rig.kinds.insert(18, buf_if);
        rig.down.send(Msg::new(9, request(pool_if, "create_buffer"), vec![Arg::NewId(18), Arg::Int(0), Arg::Int(8), Arg::Int(8), Arg::Int(32), Arg::Uint(0)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        assert!(rig.srv1.log.iter().any(|e| e.1 == "wl_shm_pool" && e.2 == "create_buffer"));
        assert!(!srv2.log.iter().any(|e| e.1 == "wl_shm_pool" && e.2 == "create_buffer"), "buffer must not be created on side before attach");

        // Attaching buffer 18 to W0 (surface 10 on side) creates it on srv2 from its recipe first.
        rig.down.send(Msg::new(10, request(surf_if, "attach"), vec![Arg::Object(18), Arg::Int(0), Arg::Int(0)]));
        rig.down.send(Msg::new(10, request(surf_if, "commit"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let make_at = srv2.log.iter().position(|e| e.1 == "wl_shm_pool" && e.2 == "create_buffer").expect("buffer brought to side");
        let attach_at = srv2.log.iter().position(|e| e.1 == "wl_surface" && e.2 == "attach").expect("attach on side");
        assert!(make_at < attach_at, "buffer recipe must run before attach on side");

        // Popup for W0 (parent xdg_surface=11 on side): new surface(19) + xdg_surface(20)
        // start on srv1, then transfer to srv2 before get_popup(22).
        rig.srv1.log.clear();
        srv2.log.clear();
        rig.kinds.insert(19, surf_if);
        rig.kinds.insert(20, xdg_if);
        rig.kinds.insert(21, pos_if);
        rig.kinds.insert(22, pop_if);
        rig.down.send(Msg::new(3, request(comp_if, "create_surface"), vec![Arg::NewId(19)]));
        rig.down.send(Msg::new(5, request(wm_if, "get_xdg_surface"), vec![Arg::NewId(20), Arg::Object(19)]));
        rig.down.send(Msg::new(5, request(wm_if, "create_positioner"), vec![Arg::NewId(21)]));
        rig.down.send(Msg::new(20, request(xdg_if, "get_popup"), vec![Arg::NewId(22), Arg::Object(11), Arg::Object(21)]));
        for _ in 0..4 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        assert!(rig.srv1.log.iter().any(|e| e.1 == "wl_surface" && e.2 == "destroy"), "popup surface must be destroyed on srv1");
        assert!(rig.srv1.log.iter().any(|e| e.1 == "xdg_surface" && e.2 == "destroy"), "popup xdg_surface must be destroyed on srv1");
        let s2_surf = srv2.log.iter().position(|e| e.1 == "wl_compositor" && e.2 == "create_surface").expect("popup surface on srv2");
        let s2_xdg = srv2.log.iter().position(|e| e.1 == "xdg_wm_base" && e.2 == "get_xdg_surface").expect("popup xdg on srv2");
        let s2_pop = srv2.log.iter().position(|e| e.1 == "xdg_surface" && e.2 == "get_popup").expect("get_popup on srv2");
        assert!(s2_surf < s2_xdg && s2_xdg < s2_pop, "transferred surface/xdg must precede get_popup on srv2");
    }

    #[test]
    fn seat_merges_pointer_and_keyboard_across_two_app_servers() {
        let mut rig = Rig::new(2);
        let ptr_if = rig.kinds[&7];
        let kbd_if = rig.kinds[&8];

        // Before split: srv1 gives keymap, repeat_info, pointer/keyboard focus on W1 (surface 14), modifiers.
        rig.srv1.send(Msg::new(8, event(kbd_if, "keymap"), vec![Arg::Uint(1), Arg::Fd(dummy_fd()), Arg::Uint(111)]));
        rig.srv1.send(Msg::new(8, event(kbd_if, "repeat_info"), vec![Arg::Int(25), Arg::Int(400)]));
        rig.srv1.send(Msg::new(7, event(ptr_if, "enter"), vec![Arg::Uint(1), Arg::Object(14), Arg::Fixed(10), Arg::Fixed(20)]));
        rig.srv1.send(Msg::new(7, event(ptr_if, "frame"), vec![]));
        rig.srv1.send(Msg::new(8, event(kbd_if, "enter"), vec![Arg::Uint(2), Arg::Object(14), Arg::Array(vec![])]));
        rig.srv1.send(Msg::new(8, event(kbd_if, "modifiers"), vec![Arg::Uint(3), Arg::Uint(1), Arg::Uint(0), Arg::Uint(0), Arg::Uint(0)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let _ = drain_down(&mut rig.down, &rig.kinds);

        // Split W0 (surface 10) to srv2.
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut srv2 = rig.connect_side(0, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        let _ = drain_down(&mut rig.down, &rig.kinds);

        let side_ptr = rig.client.sides[0].xlate.as_ref().unwrap().up_id(7).unwrap();
        let side_kbd = rig.client.sides[0].xlate.as_ref().unwrap().up_id(8).unwrap();
        let side_w0 = rig.client.sides[0].xlate.as_ref().unwrap().up_id(10).unwrap();

        // srv2 sends its keymap (size 222) and repeat_info while srv1 still owns keyboard:
        // must be stored, not sent immediately.
        srv2.send(Msg::new(side_kbd, event(kbd_if, "keymap"), vec![Arg::Uint(1), Arg::Fd(dummy_fd()), Arg::Uint(222)]));
        srv2.send(Msg::new(side_kbd, event(kbd_if, "repeat_info"), vec![Arg::Int(30), Arg::Int(500)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        assert!(drain_down(&mut rig.down, &rig.kinds).is_empty(), "side keymap must wait until side owns keyboard");

        // srv2 enters pointer on W0: program must see leave(14), frame, enter(10), frame.
        srv2.send(Msg::new(side_ptr, event(ptr_if, "enter"), vec![Arg::Uint(10), Arg::Object(side_w0), Arg::Fixed(5), Arg::Fixed(6)]));
        srv2.send(Msg::new(side_ptr, event(ptr_if, "frame"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let evs = drain_down(&mut rig.down, &rig.kinds);
        let ptr_seq: Vec<(&str, Option<u32>)> = evs.iter().filter(|e| e.0 == 7).map(|e| (e.2, if e.2 == "frame" { None } else { Some(e.3.uint(1)) })).collect();
        assert_eq!(ptr_seq, vec![("leave", Some(14)), ("frame", None), ("enter", Some(10)), ("frame", None)]);

        // srv2 leaves pointer from W0 + frame: BOTH leave AND frame must reach the program!
        srv2.send(Msg::new(side_ptr, event(ptr_if, "leave"), vec![Arg::Uint(11), Arg::Object(side_w0)]));
        srv2.send(Msg::new(side_ptr, event(ptr_if, "frame"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let evs = drain_down(&mut rig.down, &rig.kinds);
        let leave_seq: Vec<&str> = evs.iter().filter(|e| e.0 == 7).map(|e| e.2).collect();
        assert_eq!(leave_seq, vec!["leave", "frame"], "wl_pointer.frame after leave must not be dropped");

        // srv2 enters keyboard on W0 + modifiers(depressed=4), then srv1 sends a key on W1:
        // program must see leave(10), srv1 keymap(111), repeat_info, enter(14), srv1 modifiers(1), key!
        srv2.send(Msg::new(side_kbd, event(kbd_if, "enter"), vec![Arg::Uint(12), Arg::Object(side_w0), Arg::Array(vec![])]));
        srv2.send(Msg::new(side_kbd, event(kbd_if, "modifiers"), vec![Arg::Uint(13), Arg::Uint(4), Arg::Uint(0), Arg::Uint(0), Arg::Uint(0)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let evs = drain_down(&mut rig.down, &rig.kinds);
        let kbd_to_side: Vec<&str> = evs.iter().filter(|e| e.0 == 8).map(|e| e.2).collect();
        assert_eq!(kbd_to_side, vec!["leave", "keymap", "repeat_info", "enter", "modifiers"]);
        assert_eq!(evs.iter().find(|e| e.2 == "keymap").unwrap().3.uint(2), 222);

        rig.srv1.send(Msg::new(8, event(kbd_if, "key"), vec![Arg::Uint(20), Arg::Uint(999), Arg::Uint(30), Arg::Uint(1)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let evs = drain_down(&mut rig.down, &rig.kinds);
        let kbd_back: Vec<&str> = evs.iter().filter(|e| e.0 == 8).map(|e| e.2).collect();
        assert_eq!(kbd_back, vec!["leave", "keymap", "repeat_info", "enter", "modifiers", "key"]);
        assert_eq!(evs.iter().find(|e| e.2 == "keymap").unwrap().3.uint(2), 111);
        assert_eq!(evs.iter().find(|e| e.2 == "enter").unwrap().3.uint(1), 14);
        assert_eq!(evs.iter().find(|e| e.2 == "modifiers").unwrap().3.uint(1), 1);
    }

    /// A window that has captured the keyboard hears that this ended when it
    /// moves to another app_server. That one says `active` if the person
    /// allows it there, and nothing if they refuse: a viewer went on taking
    /// Olo's shortcuts for its own. The program's other window, which stays,
    /// keeps the keyboard and hears nothing.
    #[test]
    fn keyboard_capture_ends_for_the_window_that_moves() {
        let mut rig = Rig::new(2);
        let (reg, seat) = (rig.kinds[&2], 6);
        let name = b"zwp_keyboard_shortcuts_inhibit_manager_v1";
        let manager = ifs::global(name).unwrap();
        let inhibit = request(manager, "inhibit_shortcuts");
        let inhibitor = manager.requests[inhibit as usize].child_interface.unwrap();
        let global = |registry: u32| Msg::new(registry, event(reg, "global"), vec![Arg::Uint(30), Arg::Str(Some(name.to_vec())), Arg::Uint(1)]);

        // Manager 18, and an inhibitor for each window: 19 for W0, 20 for W1.
        rig.kinds.extend([(18, manager), (19, inhibitor), (20, inhibitor)]);
        rig.srv1.send(global(2));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.down.send(Msg::new(2, request(reg, "bind"), vec![Arg::Uint(30), Arg::Str(Some(name.to_vec())), Arg::Uint(1), Arg::NewId(18)]));
        rig.down.send(Msg::new(18, inhibit, vec![Arg::NewId(19), Arg::Object(10), Arg::Object(seat)]));
        rig.down.send(Msg::new(18, inhibit, vec![Arg::NewId(20), Arg::Object(14), Arg::Object(seat)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        for id in [19, 20] {
            rig.srv1.send(Msg::new(id, event(inhibitor, "active"), vec![]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let told = |rig: &mut Rig| -> Vec<(u32, &str)> { drain_down(&mut rig.down, &rig.kinds).iter().filter(|e| e.0 == 19 || e.0 == 20).map(|e| (e.0, e.2)).collect() };
        assert_eq!(told(&mut rig), [(19, "active"), (20, "active")]);

        // W0 moves to an app_server that has the manager too, and says nothing.
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut srv2 = rig.connect_side(0, 202);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        srv2.send(global(rig.client.sides[0].xlate.as_ref().unwrap().up_id(2).unwrap()));
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        assert_eq!(rig.client.sides[0].phase, Phase::Live);
        assert_eq!(srv2.log.iter().filter(|e| e.2 == "inhibit_shortcuts").count(), 1, "W0 asks for the keyboard where it came");
        assert_eq!(told(&mut rig), [(19, "inactive")]);
    }

    #[test]
    fn two_windows_on_same_screen_keep_distinct_surfaces_and_move_home() {
        let mut rig = Rig::new(3);
        // W0: surface 10, W1: surface 14, W2: surface 18 (stays on main).
        let surf_if = rig.kinds[&10];
        let xdg_if = rig.kinds[&11];
        let tl_if = rig.kinds[&12];
        let screen_b = Some(PathBuf::from("/screen-b"));

        // Split BOTH W0 and W1 back-to-back before either finishes replaying.
        rig.client.split(10, screen_b.clone()).unwrap();
        rig.client.split(14, screen_b.clone()).unwrap();
        assert_eq!(rig.client.sides.len(), 2);
        assert_eq!(rig.client.gates, 2);

        let mut srv2a = rig.connect_side(0, 202);
        let mut srv2b = rig.connect_side(1, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2a, &mut srv2b]);
        }
        assert_eq!(rig.client.sides[0].phase, Phase::Live);
        assert_eq!(rig.client.sides[1].phase, Phase::Live);

        let up_w0 = rig.client.sides[0].xlate.as_ref().unwrap().up_id(10).unwrap();
        let up_w1 = rig.client.sides[1].xlate.as_ref().unwrap().up_id(14).unwrap();
        assert_ne!(up_w0, up_w1, "two sides on the same app_server must not collide on upstream surface id");

        // Move ONLY W1 back home (None) using its upstream surface id on screen B.
        rig.client.move_window(up_w1, &|away| *away == screen_b, None).unwrap();
        assert_eq!(rig.client.sides[0].away, screen_b, "W0 must stay on screen B");
        assert_eq!(rig.client.sides[1].away, None, "W1 must move home");

        let mut srv1_side = rig.connect_side(1, 101);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2a, &mut srv1_side]);
        }
        assert_eq!(rig.client.sides[1].phase, Phase::Live);
        let up_w1_home = rig.client.sides[1].xlate.as_ref().unwrap().up_id(14).unwrap();
        assert_ne!(up_w1_home, 18, "returning side must not collide with main's live surface 18");

        // Destroying both lent windows' surfaces reaps both sides and returns to single-connection mode.
        let _ = drain_down(&mut rig.down, &rig.kinds);
        for (s, x, t) in [(10, 11, 12), (14, 15, 16)] {
            rig.down.send(Msg::new(t, request(tl_if, "destroy"), vec![]));
            rig.down.send(Msg::new(x, request(xdg_if, "destroy"), vec![]));
            rig.down.send(Msg::new(s, request(surf_if, "destroy"), vec![]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2a, &mut srv1_side]);
        assert!(rig.client.sides.is_empty(), "both sides must be reaped");
        assert!(!rig.client.split_up(), "client must return to single-connection mode");
        let down_evs = drain_down(&mut rig.down, &rig.kinds);
        for id in [10u32, 11, 12, 14, 15, 16] {
            assert!(down_evs.iter().any(|e| e.1 == "wl_display" && e.2 == "delete_id" && e.3.uint(0) == id), "reaped side must deliver delete_id for {id}");
        }
    }

    #[test]
    fn a_side_connection_never_names_a_retired_subsurface_in_a_focus_event() {
        let mut rig = Rig::new(2);
        let (reg, comp, surf, ptr, kbd) = (rig.kinds[&2], rig.kinds[&3], rig.kinds[&10], rig.kinds[&7], rig.kinds[&8]);
        let sub = ifs::global(b"wl_subcompositor").unwrap();
        let get = request(sub, "get_subsurface");
        let role = sub.requests[get as usize].child_interface.unwrap();
        rig.kinds.insert(18, sub);
        rig.down.send(Msg::new(2, request(reg, "bind"), vec![Arg::Uint(5), Arg::Str(Some(b"wl_subcompositor".to_vec())), Arg::Uint(1), Arg::NewId(18)]));
        for child in [19, 21] {
            rig.kinds.extend([(child, surf), (child + 1, role)]);
            rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(child)]));
            rig.down.send(Msg::new(18, get, vec![Arg::NewId(child + 1), Arg::Object(child), Arg::Object(10)]));
        }
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut side = rig.connect_side(0, 202);
        rig.finish_replay(&mut side);
        let seat = rig.kinds[&6];
        let get = request(seat, "get_touch");
        let touch = seat.requests[get as usize].child_interface.unwrap();
        let local_seat = rig.client.sides[0].xlate.as_ref().unwrap().up_id(6).unwrap();
        rig.srv1.send(Msg::new(6, event(seat, "capabilities"), vec![Arg::Uint(7)]));
        side.send(Msg::new(local_seat, event(seat, "capabilities"), vec![Arg::Uint(7)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        rig.kinds.insert(23, touch);
        rig.down.send(Msg::new(6, get, vec![Arg::NewId(23)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        let _ = drain_down(&mut rig.down, &rig.kinds);
        let ids = rig.client.sides[0].xlate.as_ref().unwrap();
        let [p, k, first, second, parent, dev] = [7, 8, 19, 21, 10, 23].map(|id| ids.up_id(id).unwrap());
        let enter = |server: &mut FakeServer, pointer, keyboard, surface| {
            server.send(Msg::new(pointer, event(ptr, "enter"), vec![Arg::Uint(1), Arg::Object(surface), Arg::Fixed(0), Arg::Fixed(0)]));
            server.send(Msg::new(keyboard, event(kbd, "enter"), vec![Arg::Uint(2), Arg::Object(surface), Arg::Array(vec![])]));
        };
        let focus =
            |rig: &mut Rig| drain_down(&mut rig.down, &rig.kinds).into_iter().filter(|e| matches!(e.0, 7 | 8) && matches!(e.2, "enter" | "leave")).map(|e| (e.0, e.2, e.3.uint(1))).collect::<Vec<_>>();
        enter(&mut side, p, k, first);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        assert_eq!(focus(&mut rig), [(7, "enter", 19), (8, "enter", 19)]);
        // The first child held focus. The second child's enters were
        // in flight as the program destroyed both children.
        for id in [20, 19, 22, 21] {
            rig.destroy(id);
        }
        enter(&mut side, p, k, second);
        // One finger lands on the retired child, the other on its live
        // parent. Only the second contact belongs to the program.
        for (id, surface) in [(4, second), (5, parent)] {
            side.send(Msg::new(dev, event(touch, "down"), vec![Arg::Uint(3), Arg::Uint(8), Arg::Object(surface), Arg::Int(id), Arg::Fixed(0), Arg::Fixed(0)]));
            side.send(Msg::new(dev, event(touch, "shape"), vec![Arg::Int(id), Arg::Fixed(256), Arg::Fixed(128)]));
            side.send(Msg::new(dev, event(touch, "orientation"), vec![Arg::Int(id), Arg::Fixed(0)]));
            side.send(Msg::new(dev, event(touch, "motion"), vec![Arg::Uint(9), Arg::Int(id), Arg::Fixed(0), Arg::Fixed(256)]));
            side.send(Msg::new(dev, event(touch, "up"), vec![Arg::Uint(4), Arg::Uint(10), Arg::Int(id)]));
        }
        side.send(Msg::new(dev, event(touch, "frame"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        let events = drain_down(&mut rig.down, &rig.kinds);
        assert!(!events.iter().any(|e| matches!(e.0, 7 | 8) && matches!(e.2, "enter" | "leave")));
        let contacts: Vec<_> = events
            .iter()
            .filter(|e| e.0 == 23)
            .map(|e| {
                let id = match e.2 {
                    "down" => {
                        assert_eq!(e.3.uint(2), 10);
                        e.3.int(3)
                    }
                    "motion" => e.3.int(1),
                    "up" => e.3.int(2),
                    "frame" => 0,
                    _ => e.3.int(0),
                };
                (e.2, id)
            })
            .collect();
        assert_eq!(contacts, [("down", 5), ("shape", 5), ("orientation", 5), ("motion", 5), ("up", 5), ("frame", 0)]);
        enter(&mut rig.srv1, 7, 8, 14);
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut side]);
        assert_eq!(focus(&mut rig), [(7, "enter", 14), (8, "enter", 14)]);
    }

    /// Input in a surface the program destroyed is forgotten with the
    /// surface. When a window then moves to another app_server and the
    /// pointer and the keyboard come into it there, the program hears no
    /// leave of the destroyed surface first. Once that surface's
    /// delete_id has come, a leave naming it is a fatal "unknown object"
    /// to libwayland. A drag that was over the surface still waits for
    /// its own leave, which names no surface. When the program gives the
    /// surface's id to a new window and that window moves, the drag goes
    /// on.
    #[test]
    fn moving_windows_tells_nothing_of_input_in_a_surface_the_program_destroyed() {
        let mut rig = Rig::new(2);
        let (reg, comp, wm, ptr, kbd) = (rig.kinds[&2], rig.kinds[&3], rig.kinds[&5], rig.kinds[&7], rig.kinds[&8]);
        let (surf, xdg, tl) = (rig.kinds[&10], rig.kinds[&11], rig.kinds[&12]);
        let ddm = ifs::global(b"wl_data_device_manager").unwrap();
        let dd = ddm.requests[request(ddm, "get_data_device") as usize].child_interface.unwrap();
        // Data device manager 18, data devices 19 and 20, surface X 21.
        rig.kinds.extend([(18, ddm), (19, dd), (20, dd), (21, surf)]);
        rig.down.send(Msg::new(2, request(reg, "bind"), vec![Arg::Uint(7), Arg::Str(Some(b"wl_data_device_manager".to_vec())), Arg::Uint(3), Arg::NewId(18)]));
        rig.down.send(Msg::new(18, request(ddm, "get_data_device"), vec![Arg::NewId(19), Arg::Object(6)]));
        rig.down.send(Msg::new(18, request(ddm, "get_data_device"), vec![Arg::NewId(20), Arg::Object(6)]));
        rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(21)]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);

        // X has the pointer, the keyboard and a drag (19, with no offer),
        // and the program destroys it. A second drag (20) comes into X
        // while the destroy is on its way.
        let drag = |dev: u32| Msg::new(dev, event(dd, "enter"), vec![Arg::Uint(3), Arg::Object(21), Arg::Fixed(0), Arg::Fixed(0), Arg::Object(0)]);
        rig.srv1.send(Msg::new(7, event(ptr, "enter"), vec![Arg::Uint(1), Arg::Object(21), Arg::Fixed(0), Arg::Fixed(0)]));
        rig.srv1.send(Msg::new(8, event(kbd, "enter"), vec![Arg::Uint(2), Arg::Object(21), Arg::Array(vec![])]));
        rig.srv1.send(drag(19));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        rig.srv1.send(drag(20));
        rig.down.send(Msg::new(21, request(surf, "destroy"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1]);
        let _ = drain_down(&mut rig.down, &rig.kinds);

        // W0 moves, and there the pointer and the keyboard come into it.
        rig.client.split(10, Some(PathBuf::from("/screen-b"))).unwrap();
        let mut srv2 = rig.connect_side(0, 202);
        for _ in 0..6 {
            flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        }
        let _ = drain_down(&mut rig.down, &rig.kinds);
        let x = rig.client.sides[0].xlate.as_ref().unwrap();
        let (side_ptr, side_kbd, side_w0) = (x.up_id(7).unwrap(), x.up_id(8).unwrap(), x.up_id(10).unwrap());
        srv2.send(Msg::new(side_ptr, event(ptr, "enter"), vec![Arg::Uint(10), Arg::Object(side_w0), Arg::Fixed(0), Arg::Fixed(0)]));
        srv2.send(Msg::new(side_kbd, event(kbd, "enter"), vec![Arg::Uint(11), Arg::Object(side_w0), Arg::Array(vec![])]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let input: Vec<(u32, &str, u32)> = drain_down(&mut rig.down, &rig.kinds).iter().filter(|e| (e.0 == 7 || e.0 == 8) && e.2 != "frame").map(|e| (e.0, e.2, e.3.uint(1))).collect();
        assert_eq!(input, [(7, "enter", 10), (8, "enter", 10)], "the pointer or the keyboard left X, which the program destroyed");

        // The program gives X's id to a new window, W2, which moves too.
        rig.kinds.extend([(22, xdg), (23, tl)]);
        rig.down.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(21)]));
        rig.down.send(Msg::new(5, request(wm, "get_xdg_surface"), vec![Arg::NewId(22), Arg::Object(21)]));
        rig.down.send(Msg::new(22, request(xdg, "get_toplevel"), vec![Arg::NewId(23)]));
        rig.down.send(Msg::new(21, request(surf, "commit"), vec![]));
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let _ = drain_down(&mut rig.down, &rig.kinds);
        rig.client.split(21, Some(PathBuf::from("/screen-c"))).unwrap();
        flush_and_read(&mut rig.client, &mut rig.down, &mut [&mut rig.srv1, &mut srv2]);
        let to_drags: Vec<(u32, &str)> = drain_down(&mut rig.down, &rig.kinds).iter().filter(|e| e.0 == 19 || e.0 == 20).map(|e| (e.0, e.2)).collect();
        assert_eq!(to_drags, [], "a drag over X ended when W2, given X's id, moved");
    }
}
