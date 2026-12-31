//! Bluetooth in the tray: its menu, its tip, and what its menu asks of
//! BlueZ. Each ask has a thread of its own, as connecting takes seconds,
//! and is remembered until BlueZ answers. Until then its row says what is
//! under way and can't be chosen again.

use crate::{
    Msg, cut, named_item,
    status::{self, Bluetooth, BluetoothDevice},
};
use olo_kit::{
    menu::{Menu, MenuItem},
    notify::Note,
    style::one_line,
    words::tr,
};
use olo_protocol::airpods::AirPodsState;
use olo_system::bluetooth as bt;
use std::{collections::HashMap, sync::Arc};

/// How much of a device's name the menu and the tip show.
const NAME: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    On,
    Off,
    Connect,
    Disconnect,
}

impl Ask {
    /// The menu's command, and what it's for: the adapter, or the device
    /// it names.
    fn of<'a>(command: &'a str, b: &'a Bluetooth) -> Option<(Ask, &'a str)> {
        // BlueZ can reuse hci0 and all its device paths after a
        // replacement. Only the adapter shown in the popup may act.
        let command = match command.split_once('@') {
            Some((command, address)) if address.eq_ignore_ascii_case(&b.adapter_address) => command,
            Some(_) => return None,
            None => command,
        };
        let adapter = b.adapter.as_str();
        Some(match command.split_once(' ').unwrap_or((command, "")) {
            ("on", path) if path.is_empty() || path == adapter => (Ask::On, adapter),
            ("off", path) if path.is_empty() || path == adapter => (Ask::Off, adapter),
            ("connect", device) if !device.is_empty() => (Ask::Connect, device),
            ("disconnect", device) if !device.is_empty() => (Ask::Disconnect, device),
            _ => return None,
        })
    }

    fn of_bluez(self, path: &str) -> olo_system::Result<()> {
        match self {
            Ask::On => bt::set_powered(path, true),
            Ask::Off => bt::set_powered(path, false),
            Ask::Connect => bt::connect(path),
            Ask::Disconnect => bt::disconnect(path),
        }
    }

    /// Whether BlueZ refused only because it's so already, is on its way
    /// by itself (the device connected to us, or Preferences asked), or
    /// was called off with Bluetooth.
    fn granted(self, refusal: &str) -> bool {
        let names: &[&str] = match self {
            Ask::Connect => &["AlreadyConnected", "already-connected", "InProgress", "connection-canceled", "adapter-not-powered"],
            Ask::Disconnect => &["NotConnected"],
            Ask::On | Ask::Off => &[],
        };
        names.iter().any(|n| refusal.contains(n))
    }

    fn failure(self) -> &'static str {
        match self {
            Ask::On | Ask::Off => tr("Bluetooth couldn’t be turned on or off."),
            Ask::Connect => tr("The device didn’t connect."),
            Ask::Disconnect => tr("The device couldn’t be disconnected."),
        }
    }
}

/// BlueZ can give the same paths to a different controller before
/// a request finishes. Each request and its reply share one Arc.
#[derive(Debug)]
struct Target {
    adapter: String,
    address: String,
}

impl Target {
    fn new(b: &Bluetooth) -> Arc<Self> {
        Arc::new(Self { adapter: b.adapter.clone(), address: b.adapter_address.clone() })
    }

    fn matches(&self, b: &Bluetooth) -> bool {
        self.adapter == b.adapter && self.address.eq_ignore_ascii_case(&b.adapter_address)
    }
}

/// How an ask came out.
#[derive(Debug)]
pub struct Answer {
    path: String,
    target: Arc<Target>,
    refusal: Option<String>,
}

#[derive(Debug, Clone)]
struct Asked {
    ask: Ask,
    target: Arc<Target>,
    /// The device's name.
    device: Option<String>,
    /// Bluetooth was turned off since: how this ends is no news.
    moot: bool,
}

/// The asks BlueZ hasn't answered, by what each is for (its path).
#[derive(Debug, Default, Clone)]
pub struct Asks(HashMap<String, Asked>);

impl Asks {
    /// What's being asked for `path`.
    pub fn about(&self, b: &Bluetooth, path: &str) -> Option<Ask> {
        self.0.get(path).filter(|a| a.target.matches(b)).map(|a| a.ask)
    }

    /// Do what the menu's `command` says; `send` gets the answer.
    pub fn start(&mut self, b: &Bluetooth, command: &str, send: impl FnOnce(Msg) + Send + 'static) {
        let Some((ask, path)) = Ask::of(command, b) else { return };
        // (A menu open since before the last ask still offers it.)
        if self.about(b, path).is_some() {
            return;
        }
        let device = if matches!(ask, Ask::Connect | Ask::Disconnect) {
            let Some(d) = b.devices.iter().find(|d| d.path == path) else { return };
            if !b.on() || self.turning(b).is_some() {
                return;
            }
            Some(one_line(&d.name).into_owned())
        } else {
            None
        };
        let target = Target::new(b);
        self.0.insert(path.to_owned(), Asked { ask, target: target.clone(), device, moot: false });
        let path = path.to_owned();
        std::thread::spawn(move || {
            let refusal = match status::bluetooth_demo().as_deref() {
                None => ask.of_bluez(&path).err().map(|e| e.to_string()),
                Some("refusing") => Some("made up".to_owned()),
                // (Under way for as long as anyone looks at it.)
                Some(_) => return,
            };
            if let Some(e) = &refusal {
                tracing::warn!("bluetooth: {ask:?}: {e}");
            }
            send(Msg::BluetoothAnswer(Answer { path, target, refusal }));
        });
    }

    /// As [`Asks::start`], with nobody asked.
    #[cfg(test)]
    pub fn pretend(&mut self, b: &Bluetooth, command: &str) {
        let (ask, path) = Ask::of(command, b).unwrap();
        self.0.insert(path.to_owned(), Asked { ask, target: Target::new(b), device: None, moot: false });
    }

    /// Take BlueZ's answer, `b` as it is now: what to tell the person, if
    /// it failed. What was done shows as BlueZ's signals say it.
    pub fn finish(&mut self, answer: Answer, b: Option<&Bluetooth>) -> Option<Note> {
        // A later click may already have claimed this path.
        if !Arc::ptr_eq(&self.0.get(&answer.path)?.target, &answer.target) {
            return None;
        }
        let Asked { ask, target, device, moot } = self.0.remove(&answer.path)?;
        let b = b.filter(|b| target.matches(b))?;
        if ask == Ask::Off && answer.refusal.is_none() {
            for pending in self.0.values_mut().filter(|a| a.target.matches(b)) {
                pending.moot = true;
            }
        }
        let refusal = answer.refusal?;
        let off = moot || !b.powered;
        if ask.granted(&refusal) || (off && matches!(ask, Ask::Connect | Ask::Disconnect)) {
            return None;
        }
        Some(Note::new(ask.failure()).body(device.unwrap_or_default()).icon("bluetooth").action("default", tr("Show")).shows(["bluetooth"]))
    }

    /// Being turned on or off.
    fn turning(&self, b: &Bluetooth) -> Option<Ask> {
        self.about(b, &b.adapter)
    }

    fn connecting<'a>(&self, b: &'a Bluetooth) -> impl Iterator<Item = &'a BluetoothDevice> {
        b.devices.iter().filter(move |d| self.about(b, &d.path) == Some(Ask::Connect))
    }
}

/// The dots beside the rune: dim (`Some(false)`) while a device connects
/// and none is connected yet.
pub fn dots(b: &Bluetooth, asks: &Asks) -> Option<bool> {
    let connected = b.connected().next().is_some();
    (connected || (b.on() && asks.connecting(b).next().is_some())).then_some(connected)
}

pub fn tip(b: &Bluetooth, asks: &Asks) -> String {
    let names = |devices: &mut dyn Iterator<Item = &BluetoothDevice>| devices.map(|d| cut(&one_line(&d.name), NAME)).collect::<Vec<_>>().join(", ");
    if b.not_answering && asks.turning(b).is_none() {
        return olo_kit::words::tr_keyed("Bluetooth's hardware isn't answering", "Bluetooth’s hardware isn’t answering").to_owned();
    }
    if !b.powered {
        return tr("Bluetooth is off.").to_owned();
    }
    let connecting = names(&mut asks.connecting(b));
    if !connecting.is_empty() {
        // (A cut name's "…" and the sentence's own are one; German has a
        // space between.)
        return olo_kit::tr!("Connecting to {}…", connecting).replace("… …", "…").replace("……", "…");
    }
    let connected = names(&mut b.connected());
    if connected.is_empty() { olo_kit::tr!("{}: Not Connected", tr("Bluetooth")) } else { olo_kit::tr!("{}: {}", tr("Bluetooth"), connected) }
}

/// Bluetooth's menu: on or off, the paired devices (the connected ones
/// checked, each with its level; a click connects or disconnects), and
/// its preferences.
pub fn menu(b: &Bluetooth, asks: &Asks, pods: &AirPodsState) -> Menu {
    let turning = asks.turning(b);
    let mut m = Menu::new("Bluetooth");
    if b.not_answering && turning.is_none() {
        return m
            .note(olo_kit::words::tr_keyed("Bluetooth's hardware isn't answering", "Bluetooth’s hardware isn’t answering"))
            .separator()
            .item("Open Olo Doctor", "run:olo-doctor")
            .settings_item("bluetooth", "pref:bluetooth");
    }
    // (Turned on or off, it shows what was asked for.)
    let on = turning.map_or(b.powered, |ask| ask == Ask::On);
    let command = if on { "bluetooth:off" } else { "bluetooth:on" };
    m = m.item("Bluetooth", command).checked(on).enabled(turning.is_none());
    // The adapter can change while the popup is open.
    if let Some(MenuItem::Action(action)) = m.items.last_mut() {
        action.popup_command = Some(format!("{command} {}@{}", b.adapter, b.adapter_address).into());
    }
    m = m.separator();
    if b.powered && turning.is_none() {
        for d in &b.devices {
            let ask = asks.about(b, &d.path);
            named_item(&mut m, &cut(&one_line(&d.name), NAME), format!("bluetooth:{} {}", if d.connected { "disconnect" } else { "connect" }, d.path), None);
            if let Some(MenuItem::Action(action)) = m.items.last_mut() {
                action.popup_command = Some(format!("{}@{}", action.command, b.adapter_address).into());
            }
            m = m.checked(d.connected && ask != Some(Ask::Connect)).enabled(ask.is_none());
            // An old broadcast can still be in the AirPods snapshot
            // when BlueZ reports a connection. Until the accessory
            // channel opens, use BlueZ's own battery reading.
            let level = pods.by_address(&d.address).filter(|p| p.connected && p.linked && !d.address.is_empty()).and_then(|p| p.lowest()).or(d.battery).filter(|_| d.connected);
            let detail = match ask {
                Some(Ask::Connect) => Some(tr("Connecting…").to_owned()),
                Some(_) => Some(tr("Disconnecting…").to_owned()),
                None => level.map(|l| format!("{l}%")),
            };
            if let Some(detail) = detail {
                m = m.detail(detail);
            }
        }
        if b.devices.is_empty() {
            m = m.note("No Paired Devices");
        }
        m = m.separator();
    }
    m.settings_item("bluetooth", "pref:bluetooth")
}
