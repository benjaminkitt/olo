//! Remote control over libei (the RemoteDesktop portal's ConnectToEIS):
//! a program the person has let control the computer (Chrome Remote
//! Desktop, a KVM such as Deskflow, an agent) sends input as a libei
//! sender. app_server listens on a socket of its own
//! (`olo_protocol::eis_socket`) that nothing announces (no
//! `LIBEI_SOCKET` for every program to find, as before): it takes a
//! connection only from olo-portal, and only once the portal has granted
//! one (`Request::RemoteControl`, after the person said yes in its
//! picker), with the devices granted and no others. The portal hands the
//! connected socket to the program. Its input becomes synthetic input
//! (`SyntheticEvent`), as an agent's does, on every backend. The session
//! ending (the program closing it, or Stop in Deskbar) closes its
//! connections (`Request::RemoteControlEnd`).

use std::{
    os::fd::AsFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_protocol::{SyntheticEvent as S, TouchPhase, remote};
use smithay::{
    backend::{
        input::InputEvent,
        libei::{EiInput, EiInputConnection, EiInputEvent, EiInputSeat, EiRegion, ScrollEvent},
    },
    input::keyboard::XkbConfig,
    reexports::{
        calloop::{LoopHandle, PostAction, RegistrationToken},
        reis::{calloop::EisListenerSource, eis},
    },
    utils::Rectangle,
};
use tracing::{info, warn};

use crate::state::{AnvilState, Backend};

/// A grant not taken by then lapses.
const GRANT_LAPSES: Duration = Duration::from_secs(10);
/// A wheel's notch, in libei's 120ths.
const NOTCH: i32 = 120;

/// A connection the portal may make, for a session.
struct Grant {
    /// olo-portal's process (who asked, who must connect).
    pid: i32,
    session: String,
    devices: u32,
    at: Instant,
}

/// A program's connection.
struct Live {
    id: u64,
    session: String,
    devices: u32,
    token: RegistrationToken,
    /// Once it has connected: its seat (its absolute devices' regions
    /// follow the displays), and the connection (to close it from here).
    seat: Option<EiInputSeat>,
    connection: Option<eis::Connection>,
    /// Wheel turned in 120ths of a notch, not yet a whole notch.
    wheel: (i32, i32),
}

/// A translated keysym holds its key and any Shift it needs independently.
/// Two letters from the same connection can overlap.
struct HeldKeysym {
    connection: Option<u64>,
    keysym: u32,
    source: u64,
    code: u32,
    shift: Option<u32>,
}

#[derive(Default)]
pub struct Remote {
    path: Option<PathBuf>,
    grants: Vec<Grant>,
    live: Vec<Live>,
    next: u64,
    keysyms: Vec<HeldKeysym>,
    /// Each source's raw keys in press order, before shortcut translation.
    keys: Vec<(u64, u32)>,
    /// Keys held both at the desk and by at least one connection.
    local: std::collections::HashSet<u32>,
}

pub(crate) fn pointer_id(id: u64) -> String {
    format!("libei-{id}")
}

impl Remote {
    pub(crate) fn new_source(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }

    /// Raw IPC keys share the keyboard's hold. While a translated
    /// keysym or a remote device also holds the key, only `local`
    /// distinguishes the keyboard's hold from those other sources.
    pub(crate) fn local_key_down(&self, key: u32, keymap_down: impl FnOnce() -> bool) -> bool {
        if self.keys.iter().any(|&(_, k)| k == key) { self.local.contains(&key) } else { keymap_down() }
    }

    pub(crate) fn local_keysym_down(&self, keysym: u32) -> bool {
        self.keysyms.iter().any(|k| k.connection.is_none() && k.keysym == keysym)
    }

    /// The keymap sees one press and one release, even when several
    /// controllers hold Shift, or the person holds it too.
    pub(crate) fn key_transition(&mut self, remote: Option<u64>, key: u32, pressed: bool, already_down: impl FnOnce() -> bool) -> bool {
        let held = self.keys.iter().any(|&(_, k)| k == key);
        let Some(id) = remote else {
            if held {
                if pressed {
                    self.local.insert(key);
                } else {
                    self.local.remove(&key);
                }
            }
            return !held;
        };
        if pressed {
            if self.keys.contains(&(id, key)) || self.keys.iter().filter(|(by, _)| *by == id).count() >= crate::ipc::OWNED_MOST {
                return false;
            }
            self.keys.push((id, key));
            if !held && already_down() {
                self.local.insert(key);
            }
            !held && !self.local.contains(&key)
        } else {
            let Some(at) = self.keys.iter().position(|&k| k == (id, key)) else { return false };
            self.keys.remove(at);
            !self.keys.iter().any(|&(_, k)| k == key) && !self.local.remove(&key)
        }
    }

    pub(crate) fn forget_keys(&mut self) {
        self.keys.clear();
        self.local.clear();
        self.keysyms.clear();
    }
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote").field("grants", &self.grants.len()).field("live", &self.live.len()).finish()
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        // (reis unlinks its socket as the listener drops; this is the
        // path's, in case it was never made.)
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The process at the other end of a socket.
fn peer_pid(fd: impl AsFd) -> Option<i32> {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero ucred is valid, and getsockopt writes at most
    // `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(fd.as_fd().as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (got == 0).then_some(cred.pid)
}

/// The libei socket for `display`, listened on: connections go to
/// `AnvilState::remote_accept`.
pub fn listen<B: Backend>(handle: &LoopHandle<'static, AnvilState<B>>, display: &str) -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = olo_protocol::eis_socket(Path::new(&runtime), display);
    // (Left by an app_server before this one on the display: only one
    // holds the display at a time.)
    let _ = std::fs::remove_file(&path);
    let listener = match eis::Listener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            warn!(path = %path.display(), "remote control: can't listen: {e}");
            return None;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let inserted = handle.insert_source(EisListenerSource::new(listener), |context, _, state| {
        state.remote_accept(context);
        Ok(PostAction::Continue)
    });
    if let Err(e) = inserted {
        warn!("remote control: can't listen: {e}");
        return None;
    }
    Some(path)
}

/// Where an absolute device may point: each display, in the global
/// logical space (`mapping_id`: its connector, as the portal's screen
/// shares name it).
fn regions<B: Backend>(state: &AnvilState<B>) -> Vec<EiRegion> {
    state
        .space
        .outputs()
        .filter_map(|o| {
            let rect: Rectangle<i32, smithay::utils::Logical> = state.space.output_geometry(o)?;
            Some(EiRegion { rect, scale: o.current_scale().fractional_scale() as f32, mapping_id: Some(o.name()) })
        })
        .collect()
}

impl<B: Backend> AnvilState<B> {
    /// Listen for libei connections on this display (at start).
    pub fn remote_listen(&mut self) {
        let display = self.socket_name.clone().unwrap_or_else(olo_xdg::display_name);
        self.remote.path = listen(&self.handle, &display);
    }

    /// `Request::RemoteControl` from `pid` (olo-portal's, checked by
    /// the caller): its next connection is `session`'s.
    pub fn remote_grant(&mut self, pid: i32, session: String, devices: u32) {
        self.remote.grants.retain(|g| g.at.elapsed() < GRANT_LAPSES);
        info!(session, devices, "remote control granted");
        self.remote.grants.push(Grant { pid, session, devices, at: Instant::now() });
    }

    /// `Request::RemoteControlEnd`: the session's connections close.
    pub fn remote_end(&mut self, session: &str) {
        self.remote.grants.retain(|g| g.session != session);
        let (gone, kept): (Vec<Live>, Vec<Live>) = std::mem::take(&mut self.remote.live).into_iter().partition(|l| l.session == session);
        self.remote.live = kept;
        for l in gone {
            if let Some(c) = &l.connection {
                c.disconnected(0, eis::connection::DisconnectReason::Disconnected, Some("The remote control session ended."));
                if let Some(b) = smithay::reexports::reis::Interface::as_object(c).backend() {
                    let _ = b.flush();
                }
            }
            self.handle.remove(l.token);
            self.remote_release(l.id);
            info!(session, "remote control connection closed");
        }
    }

    /// A connection to the socket: taken if olo-portal granted it.
    fn remote_accept(&mut self, context: eis::Context) {
        let pid = peer_pid(&context);
        self.remote.grants.retain(|g| g.at.elapsed() < GRANT_LAPSES);
        let Some(i) = self.remote.grants.iter().position(|g| Some(g.pid) == pid) else {
            warn!(?pid, "remote control: a connection nobody granted, refused");
            return;
        };
        let grant = self.remote.grants.remove(i);
        let id = self.remote.new_source();
        let source = EiInput::new(context);
        let token = match self.handle.insert_source(source, move |event, connection, state| state.remote_event(id, event, connection)) {
            Ok(t) => t,
            Err(e) => {
                warn!("remote control: can't take the connection: {}", e.error);
                return;
            }
        };
        info!(session = grant.session, devices = grant.devices, "remote control connected");
        self.remote.live.push(Live { id, session: grant.session, devices: grant.devices, token, seat: None, connection: None, wheel: (0, 0) });
    }

    fn remote_event(&mut self, id: u64, event: EiInputEvent, connection: &mut EiInputConnection) {
        let Some(i) = self.remote.live.iter().position(|l| l.id == id) else { return };
        match event {
            EiInputEvent::Connected => {
                let devices = self.remote.live[i].devices;
                let seat = connection.add_seat("Olo");
                if devices & remote::KEYBOARD != 0 {
                    self.remote_keyboard(&seat);
                    seat.add_text("Olo text");
                }
                let regions = regions(self);
                if devices & remote::POINTER != 0 {
                    seat.add_pointer("Olo pointer");
                    seat.add_pointer_absolute("Olo absolute pointer", &regions);
                }
                if devices & remote::TOUCHSCREEN != 0 {
                    seat.add_touch("Olo touch screen", &regions);
                }
                let l = &mut self.remote.live[i];
                l.seat = Some(seat);
                l.connection = Some(connection.eis_connection().clone());
            }
            EiInputEvent::Disconnected => {
                let l = self.remote.live.remove(i);
                info!(session = l.session, "remote control disconnected");
                self.remote_release(id);
            }
            EiInputEvent::Event(e) => {
                let devices = self.remote.live[i].devices;
                for s in self.remote_synthetic(i, e) {
                    // Only what was granted (the seat has no other devices,
                    // so this is belt and braces).
                    let needs = match &s {
                        S::Key { .. } | S::Keysym { .. } => remote::KEYBOARD,
                        S::Touch { .. } => remote::TOUCHSCREEN,
                        _ => remote::POINTER,
                    };
                    if devices & needs != 0 {
                        self.synthetic_input_from(s, crate::swipe::Hand::Anyone, Some(id));
                    }
                }
            }
            EiInputEvent::TextKeysym { keysym, state } => {
                if self.remote.live[i].devices & remote::KEYBOARD != 0 {
                    self.synthetic_input_from(S::Keysym { keysym, pressed: state == smithay::backend::input::KeyState::Pressed }, crate::swipe::Hand::Anyone, Some(id));
                }
            }
            EiInputEvent::TextUtf8 { text } => {
                if self.remote.live[i].devices & remote::KEYBOARD != 0 {
                    self.type_text(&text);
                }
            }
        }
    }

    /// A libei event as synthetic input (none for what isn't input).
    fn remote_synthetic(&mut self, i: usize, e: InputEvent<EiInput>) -> Vec<S> {
        use smithay::reexports::reis::eis::{button::ButtonState, keyboard::KeyState};
        match e {
            InputEvent::PointerMotion { event } => vec![S::MoveBy { dx: event.dx.into(), dy: event.dy.into() }],
            InputEvent::PointerMotionAbsolute { event } => vec![S::Move { x: event.dx_absolute.into(), y: event.dy_absolute.into() }],
            InputEvent::PointerButton { event } => vec![S::Button { button: event.button, pressed: event.state == ButtonState::Press }],
            InputEvent::Keyboard { event } => vec![S::Key { key: event.key, pressed: event.state == KeyState::Press }],
            InputEvent::PointerAxis { event } => match event {
                ScrollEvent::Delta(d) => vec![S::Scroll { dx: d.dx.into(), dy: d.dy.into(), at_us: None }],
                // Stopped (a glide may follow) or cancelled: the fingers
                // lifted, either way.
                ScrollEvent::Stop(_) | ScrollEvent::Cancel(_) => vec![S::Scroll { dx: 0.0, dy: 0.0, at_us: None }],
                ScrollEvent::Discrete(d) => {
                    let w = &mut self.remote.live[i].wheel;
                    w.0 += d.discrete_dx;
                    w.1 += d.discrete_dy;
                    let (dx, dy) = (w.0 / NOTCH, w.1 / NOTCH);
                    w.0 -= dx * NOTCH;
                    w.1 -= dy * NOTCH;
                    if dx == 0 && dy == 0 { Vec::new() } else { vec![S::Wheel { dx, dy }] }
                }
            },
            InputEvent::TouchDown { event } => vec![S::Touch { slot: event.touch_id, phase: TouchPhase::Down, x: event.x.into(), y: event.y.into(), window: None }],
            InputEvent::TouchMotion { event } => vec![S::Touch { slot: event.touch_id, phase: TouchPhase::Motion, x: event.x.into(), y: event.y.into(), window: None }],
            InputEvent::TouchUp { event } => vec![S::Touch { slot: event.touch_id, phase: TouchPhase::Up, x: 0.0, y: 0.0, window: None }],
            InputEvent::TouchCancel { event } => vec![S::Touch { slot: event.touch_id, phase: TouchPhase::Up, x: 0.0, y: 0.0, window: None }],
            _ => Vec::new(),
        }
    }

    /// The displays changed: what absolute devices point at follows.
    pub fn remote_displays_changed(&mut self) {
        if self.remote.live.iter().all(|l| l.seat.is_none()) {
            return;
        }
        let regions = regions(self);
        for l in &self.remote.live {
            if let Some(seat) = &l.seat {
                seat.update_regions(&regions);
            }
        }
    }

    /// `seat`'s keyboard, on the person's layout: in place of the one it
    /// had, if it had one.
    fn remote_keyboard(&self, seat: &EiInputSeat) {
        let [layout, variant, options] = self.layout_in_use.clone();
        let keyboard = olo_protocol::KeyboardSettings { layout, variant, options, ..Default::default() };
        if seat.add_keyboard("Olo keyboard", crate::desktop::xkb_config(&keyboard)).is_err() {
            let _ = seat.add_keyboard("Olo keyboard", XkbConfig::default());
        }
    }

    /// The keyboard's layout changed: programs controlling the computer
    /// send keys by the one they were given, so they are given the new one.
    pub fn remote_layout_changed(&self) {
        for l in self.remote.live.iter().filter(|l| l.devices & remote::KEYBOARD != 0) {
            if let Some(seat) = &l.seat {
                self.remote_keyboard(seat);
            }
        }
    }

    /// End this connection's drag and release its keys in reverse order,
    /// including the Shift added for a keysym.
    fn remote_release(&mut self, id: u64) {
        self.buttons_gone(Some(&pointer_id(id)));
        let symbols: Vec<_> = self.remote.keysyms.iter().rev().filter_map(|k| (k.connection == Some(id)).then_some(k.keysym)).collect();
        for keysym in symbols {
            self.keysym_input(keysym, false, Some(id));
        }
        let keys: Vec<_> = self.remote.keys.iter().rev().filter_map(|&(by, key)| (by == id).then_some(key)).collect();
        for key in keys {
            self.synthetic_input_from(S::Key { key, pressed: false }, crate::swipe::Hand::Anyone, Some(id));
        }
    }

    /// Text typed as keys, each character on a keymap of its own (libei's
    /// text device; as `insert_keys` does).
    pub fn type_text(&mut self, text: &str) {
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let keysyms: Vec<_> = text
            .chars()
            .map(|c| match c {
                '\n' => smithay::input::keyboard::xkb::Keysym::Return,
                '\t' => smithay::input::keyboard::xkb::Keysym::Tab,
                c => smithay::input::keyboard::xkb::utf32_to_keysym(c as u32),
            })
            .filter(|k| k.raw() != 0)
            .collect();
        keyboard.inject_text_keysyms(self, &keysyms);
    }

    /// The key (evdev code) that types `keysym` on the keyboard's layout
    /// as it is, and whether with Shift; None if none does without more
    /// (AltGr's level, or not on the layout).
    pub fn key_for_keysym(&mut self, keysym: u32) -> Option<(u32, bool)> {
        let keyboard = self.seat.get_keyboard()?;
        keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap();
            // SAFETY: read only, the state's own keymap, not kept.
            let keymap = unsafe { xkb.keymap() };
            let layout = xkb.active_layout().0;
            let want = smithay::input::keyboard::xkb::Keysym::new(keysym);
            let mut found = None;
            keymap.key_for_each(|_, code| {
                if found.is_some_and(|(_, shift): (u32, bool)| !shift) {
                    return;
                }
                for level in 0..keymap.num_levels_for_key(code, layout).min(2) {
                    if keymap.key_get_syms_by_level(code, layout, level).contains(&want) && code.raw() >= 8 {
                        let better = match found {
                            None => true,
                            Some((_, shift)) => shift && level == 0,
                        };
                        if better {
                            found = Some((code.raw() - 8, level == 1));
                        }
                    }
                }
            });
            found
        })
    }

    /// Hold the key that types this symbol, including Shift if needed.
    /// Resolving it again on release after a layout change (US to German)
    /// let go of another key and left the first down.
    pub(crate) fn keysym_input(&mut self, keysym: u32, pressed: bool, remote: Option<u64>) {
        use crate::keymap::code::{LEFTSHIFT, RIGHTSHIFT};
        let send = |this: &mut Self, source, key, pressed| this.deliver_synthetic(S::Key { key, pressed }, crate::swipe::Hand::Anyone, Some(source));
        let held = self.remote.keysyms.iter().position(|k| k.connection == remote && k.keysym == keysym);
        if !pressed {
            if let Some(i) = held {
                let key = self.remote.keysyms.remove(i);
                send(self, key.source, key.code, false);
                if let Some(shift) = key.shift {
                    send(self, key.source, shift, false);
                }
            }
            return;
        }
        // A repeated character gets only one release.
        if held.is_some() || self.remote.keysyms.iter().filter(|k| k.connection == remote).count() >= crate::ipc::OWNED_MOST {
            return;
        }
        match self.key_for_keysym(keysym) {
            Some((code, shift)) => {
                let source = self.remote.new_source();
                // Share an existing Shift press, including a right Shift.
                let shift = shift.then(|| if self.keymap.is_held(&[RIGHTSHIFT]) { RIGHTSHIFT } else { LEFTSHIFT });
                if let Some(shift) = shift {
                    send(self, source, shift, true);
                }
                self.remote.keysyms.push(HeldKeysym { connection: remote, keysym, source, code, shift });
                send(self, source, code, true);
            }
            // (On a keymap of its own, as text is typed: any keysym. It
            // goes up as it is typed.)
            None => {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.inject_text_keysyms(self, &[smithay::input::keyboard::xkb::Keysym::new(keysym)]);
                }
            }
        }
    }
}
