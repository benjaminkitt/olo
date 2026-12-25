//! Bluetooth in the tray: its menu, its tip, and what its menu asks of
//! BlueZ. Each ask has a thread of its own, as connecting takes seconds,
//! and is remembered until BlueZ answers. Until then its row says what is
//! under way and can't be chosen again.

use crate::{
    Msg, cut, named_item,
    status::{self, Bluetooth, BluetoothDevice},
};
use olo_kit::{menu::Menu, notify::Note, words::tr};
use olo_protocol::airpods::AirPodsState;
use olo_system::bluetooth as bt;
use std::collections::HashMap;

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
    fn of<'a>(command: &'a str, adapter: &'a str) -> Option<(Ask, &'a str)> {
        Some(match command.split_once(' ').unwrap_or((command, "")) {
            ("on", "") => (Ask::On, adapter),
            ("off", "") => (Ask::Off, adapter),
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
            Ask::On | Ask::Off => tr("Bluetooth couldn't be turned on or off."),
            Ask::Connect => tr("The device didn't connect."),
            Ask::Disconnect => tr("The device couldn't be disconnected."),
        }
    }
}

/// How an ask came out.
#[derive(Debug)]
pub struct Answer {
    path: String,
    refusal: Option<String>,
}

#[derive(Debug, Clone)]
struct Asked {
    ask: Ask,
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
    pub fn about(&self, path: &str) -> Option<Ask> {
        self.0.get(path).map(|a| a.ask)
    }

    /// Do what the menu's `command` says; `send` gets the answer.
    pub fn start(&mut self, b: &Bluetooth, command: &str, send: impl FnOnce(Msg) + Send + 'static) {
        let Some((ask, path)) = Ask::of(command, &b.adapter) else { return };
        // (A menu open since before the last ask still offers it.)
        if self.about(path).is_some() {
            return;
        }
        if ask == Ask::Off {
            self.0.values_mut().for_each(|a| a.moot = true);
        }
        let device = b.devices.iter().find(|d| d.path == path).map(|d| d.name.clone());
        self.0.insert(path.to_owned(), Asked { ask, device, moot: false });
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
            send(Msg::BluetoothAnswer(Answer { path, refusal }));
        });
    }

    /// As [`Asks::start`], with nobody asked.
    #[cfg(test)]
    pub fn pretend(&mut self, b: &Bluetooth, command: &str) {
        let (ask, path) = Ask::of(command, &b.adapter).unwrap();
        self.0.insert(path.to_owned(), Asked { ask, device: None, moot: false });
    }

    /// Take BlueZ's answer, `b` as it is now: what to tell the person, if
    /// it failed. What was done shows as BlueZ's signals say it.
    pub fn finish(&mut self, answer: Answer, b: Option<&Bluetooth>) -> Option<Note> {
        let Asked { ask, device, moot } = self.0.remove(&answer.path)?;
        let refusal = answer.refusal?;
        let off = moot || !b.is_some_and(|b| b.powered);
        if ask.granted(&refusal) || (off && matches!(ask, Ask::Connect | Ask::Disconnect)) {
            return None;
        }
        Some(Note::new(ask.failure()).body(device.unwrap_or_default()).icon("bluetooth").action("default", tr("Show")).shows(["bluetooth"]))
    }

    /// Being turned on or off.
    fn turning(&self, b: &Bluetooth) -> Option<Ask> {
        self.about(&b.adapter)
    }

    fn connecting<'a>(&self, b: &'a Bluetooth) -> impl Iterator<Item = &'a BluetoothDevice> {
        b.devices.iter().filter(|d| self.about(&d.path) == Some(Ask::Connect))
    }
}

/// The dots beside the rune: dim (`Some(false)`) while a device connects
/// and none is connected yet.
pub fn dots(b: &Bluetooth, asks: &Asks) -> Option<bool> {
    let connected = b.connected().next().is_some();
    (connected || (b.on() && asks.connecting(b).next().is_some())).then_some(connected)
}

pub fn tip(b: &Bluetooth, asks: &Asks) -> String {
    let names = |devices: &mut dyn Iterator<Item = &BluetoothDevice>| devices.map(|d| cut(&d.name, NAME)).collect::<Vec<_>>().join(", ");
    if b.not_answering && asks.turning(b).is_none() {
        return tr("Bluetooth's hardware isn't answering").to_owned();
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
    if connected.is_empty() { olo_kit::tr!("{}: Not Connected", "Bluetooth") } else { format!("Bluetooth: {connected}") }
}

/// Bluetooth's menu: on or off, the paired devices (the connected ones
/// checked, each with its level; a click connects or disconnects), and
/// its preferences.
pub fn menu(b: &Bluetooth, asks: &Asks, pods: &AirPodsState) -> Menu {
    let turning = asks.turning(b);
    let mut m = Menu::new("Bluetooth");
    if b.not_answering && turning.is_none() {
        return m.note("Bluetooth's hardware isn't answering").separator().item("Open Olo Doctor", "run:olo-doctor").settings_item("bluetooth", "pref:bluetooth");
    }
    // (Turned on or off, it shows what was asked for.)
    let on = turning.map_or(b.powered, |ask| ask == Ask::On);
    m = m.item("Bluetooth", if on { "bluetooth:off" } else { "bluetooth:on" }).checked(on).enabled(turning.is_none()).separator();
    if b.powered && turning.is_none() {
        for d in &b.devices {
            let ask = asks.about(&d.path);
            named_item(&mut m, &cut(&d.name, NAME), format!("bluetooth:{} {}", if d.connected { "disconnect" } else { "connect" }, d.path), None);
            m = m.checked(d.connected && ask != Some(Ask::Connect)).enabled(ask.is_none());
            // (AirPods tell their levels to Olo's own service, not to BlueZ.)
            let level = pods.by_address(&d.address).and_then(|p| p.lowest()).or(d.battery).filter(|_| d.connected);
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
