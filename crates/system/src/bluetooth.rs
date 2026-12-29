//! BlueZ: the adapter, devices nearby and paired, pairing (with an
//! agent for passkeys and PINs), connecting and forgetting.
//!
//! Preferences asks BlueZ to make its agent the default while it is
//! registered so it can also answer a pairing started on a phone.

use std::collections::{HashMap, HashSet};

use zbus::blocking::Connection;
use zvariant::{OwnedObjectPath, OwnedValue};

use crate::{Result, bus};

const DEST: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const BATTERY: &str = "org.bluez.Battery1";
const AGENT_PATH: &str = "/com/olodesktop/bluez/agent";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    pub path: String,
    /// The name others see ("aurora").
    pub name: String,
    pub address: String,
    pub powered: bool,
    /// BlueZ's word for the controller's power ("on", "off",
    /// "off-enabling", "on-disabling", "off-blocked").
    pub power_state: String,
    pub discoverable: bool,
    pub discovering: bool,
    /// Its Class of Device: what it says this computer is (a laptop; a
    /// hands-free device, for an iPhone: [`Adapter::hands_free`]).
    pub class: u32,
}

impl Adapter {
    /// It says this computer is a hands-free device (Audio/Video,
    /// Hands-Free: the major and minor classes, whatever the service
    /// bits), which an iPhone wants of a computer to offer it its
    /// contacts (Olo Doctor's Present as Hands-Free).
    pub fn hands_free(&self) -> bool {
        self.class & 0x1ffc == 0x0408
    }

    /// The controller doesn't answer: BlueZ has it powered and its power
    /// off, or the other way round, which isn't a change under way (those
    /// are "off-enabling" and "on-disabling"). So a controller looks whose
    /// driver fails every command (Intel's `btintel_pcie` with ENODEV,
    /// 2026-11-09): nothing connects, AirPods sit at Connecting….
    pub fn not_answering(&self) -> bool {
        (self.powered && self.power_state == "off") || (!self.powered && self.power_state == "on")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub path: String,
    pub name: String,
    pub address: String,
    /// freedesktop icon name BlueZ derives from the class ("audio-headset").
    pub icon: String,
    /// The device told us its name (unnamed ones are mostly anonymous
    /// beacons and phones nearby, not worth listing).
    pub named: bool,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    /// Signal strength while discovering (dBm).
    pub rssi: Option<i16>,
    /// Battery level, for devices that report it.
    pub battery: Option<u8>,
    /// Its vendor and product, as BlueZ has them
    /// ("bluetooth:v004Cp2024d1D0A": Apple's AirPods Pro).
    pub modalias: Option<String>,
}

impl Device {
    /// The kind of device, in words.
    pub fn kind(&self) -> &'static str {
        match self.icon.as_str() {
            "audio-headset" | "audio-headphones" => "Headphones",
            "audio-card" => "Speaker",
            "input-keyboard" => "Keyboard",
            "input-mouse" => "Mouse",
            "input-tablet" => "Tablet",
            "input-gaming" => "Game controller",
            "phone" => "Phone",
            "computer" => "Computer",
            "printer" => "Printer",
            "camera-photo" | "camera-video" => "Camera",
            "network-wireless" => "Network",
            _ => "Device",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub adapter: Option<Adapter>,
    /// Paired first, then by name.
    pub devices: Vec<Device>,
}

pub(crate) type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn get<T: TryFrom<OwnedValue>>(props: &HashMap<String, OwnedValue>, key: &str) -> Option<T> {
    props.get(key).and_then(|v| T::try_from(v.try_clone().ok()?).ok())
}

/// The first adapter and every device BlueZ knows about. Ok with no
/// adapter when there's no Bluetooth; Err when BlueZ isn't running and
/// the bus couldn't start it.
pub fn status() -> Result<Status> {
    bus::call(bus::system()?, DEST, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &()).map(status_of)
}

/// As [`status`], but the bus isn't to start BlueZ for it: None while it
/// isn't running. For whoever follows BlueZ with [`watch`], which also
/// hears it stop: asking with [`status`] then would start it again, and
/// nobody could stop Bluetooth's service.
pub fn status_if_running() -> Result<Option<Status>> {
    Ok(objects_if_running(bus::system()?)?.map(status_of))
}

/// BlueZ's objects, asked for as [`status_if_running`] does.
pub(crate) fn objects_if_running(conn: &Connection) -> Result<Option<Objects>> {
    bus::call_if_running(conn, DEST, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &())
}

fn status_of(objects: Objects) -> Status {
    let mut paths: Vec<&OwnedObjectPath> = objects.keys().collect();
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let adapter = paths.iter().find_map(|p| {
        let a = objects[*p].get(ADAPTER)?;
        Some(Adapter {
            path: p.as_str().to_owned(),
            name: get::<String>(a, "Alias").or_else(|| get(a, "Name")).unwrap_or_default(),
            address: get(a, "Address").unwrap_or_default(),
            powered: get(a, "Powered").unwrap_or(false),
            power_state: get(a, "PowerState").unwrap_or_default(),
            discoverable: get(a, "Discoverable").unwrap_or(false),
            discovering: get(a, "Discovering").unwrap_or(false),
            class: get(a, "Class").unwrap_or(0),
        })
    });
    let mut devices: Vec<Device> = paths
        .iter()
        .filter(|p| adapter.as_ref().is_some_and(|a| p.as_str().starts_with(&format!("{}/", a.path))))
        .filter_map(|p| {
            let ifaces = &objects[*p];
            let d = ifaces.get(DEVICE)?;
            let address: String = get(d, "Address").unwrap_or_default();
            Some(Device {
                path: p.as_str().to_owned(),
                name: get::<String>(d, "Alias").or_else(|| get(d, "Name")).unwrap_or_else(|| address.clone()),
                address,
                named: d.contains_key("Name"),
                icon: get(d, "Icon").unwrap_or_default(),
                paired: get(d, "Paired").unwrap_or(false),
                connected: get(d, "Connected").unwrap_or(false),
                trusted: get(d, "Trusted").unwrap_or(false),
                rssi: get(d, "RSSI"),
                battery: ifaces.get(BATTERY).and_then(|b| get(b, "Percentage")),
                modalias: get(d, "Modalias"),
            })
        })
        .collect();
    devices.sort_by(|a, b| b.paired.cmp(&a.paired).then(b.connected.cmp(&a.connected)).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Status { adapter, devices }
}

pub fn set_powered(adapter: &str, on: bool) -> Result<()> {
    bus::set_property(bus::system()?, DEST, adapter, ADAPTER, "Powered", on)
}

pub fn set_discoverable(adapter: &str, on: bool) -> Result<()> {
    bus::set_property(bus::system()?, DEST, adapter, ADAPTER, "Discoverable", on)
}

/// Look for devices until [`stop_discovery`] (or this process ends).
pub fn start_discovery(adapter: &str) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, adapter, ADAPTER, "StartDiscovery", &())
}

pub fn stop_discovery(adapter: &str) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, adapter, ADAPTER, "StopDiscovery", &())
}

/// Pair with a device (asking through the agent if it wants a passkey),
/// then trust it so it may reconnect by itself. Blocks until done.
pub fn pair(device: &str) -> Result<()> {
    let c = bus::system()?;
    bus::call::<_, ()>(c, DEST, device, DEVICE, "Pair", &())?;
    bus::set_property(c, DEST, device, DEVICE, "Trusted", true)
}

/// Pair with a phone the way that gives it one bond for both its radios
/// (Classic and low energy) and one entry for this computer on it:
/// connect to it unpaired, and the phone, refusing to be connected to
/// without security, starts the pairing itself; leading the link, it
/// then derives the low-energy keys too. A `Pair` from here gave an
/// iPhone a Classic bond only on an Intel controller, and two entries
/// for the computer (BlueFerry's notes, which found this way the one
/// that works on Intel's and MediaTek's). Where the controller ends the
/// connection before pairing finishes, `Pair` as [`pair`] does; a code
/// said to differ, or pairing cancelled, isn't tried again. The code is
/// asked through the agent either way. Blocks until done.
pub fn pair_phone(device: &str) -> Result<()> {
    let c = bus::system()?;
    let connected = bus::call::<_, ()>(c, DEST, device, DEVICE, "Connect", &());
    let paired = bus::property::<bool>(c, DEST, device, DEVICE, "Paired").unwrap_or(false);
    match connected {
        Err(e) if !paired && ["AuthenticationRejected", "AuthenticationCanceled", "Canceled"].iter().any(|n| e.to_string().contains(n)) => Err(e),
        _ if !paired => pair(device),
        _ => bus::set_property(c, DEST, device, DEVICE, "Trusted", true),
    }
}

pub fn connect(device: &str) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, device, DEVICE, "Connect", &())
}

pub fn disconnect(device: &str) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, device, DEVICE, "Disconnect", &())
}

pub fn cancel_pairing(device: &str) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, device, DEVICE, "CancelPairing", &())
}

/// Forget a device (unpair and drop it).
pub fn remove(adapter: &str, device: &str) -> Result<()> {
    let path = zvariant::ObjectPath::try_from(device)?;
    bus::call::<_, ()>(bus::system()?, DEST, adapter, ADAPTER, "RemoveDevice", &(path,))
}

// ---- the agent -----------------------------------------------------------------

/// What a device being paired asks of the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Does the device show this number too?
    Confirm(u32),
    /// Type this number on the device (a keyboard), then Return. Needs no
    /// answer: it stays up until the pairing ends.
    ShowPasskey(u32),
    /// Type this PIN on the device.
    ShowPin(String),
    /// The device needs a PIN typed here (old devices: often 0000).
    EnterPin,
    /// The device needs a passkey typed here.
    EnterPasskey,
    /// May the device pair (it asked, not us)?
    Authorize,
}

/// A question from BlueZ, answered with [`Question::answer`]. Dropping
/// it unanswered rejects.
pub struct Question {
    /// The device's name, and its path.
    pub device: String,
    pub path: String,
    pub ask: Ask,
    reply: Option<async_channel::Sender<Option<String>>>,
}

impl Question {
    /// `None` rejects; `Some(text)` accepts (the PIN or passkey typed, or
    /// anything for questions that only want a yes).
    pub fn answer(mut self, answer: Option<String>) {
        if let Some(r) = self.reply.take() {
            let _ = r.try_send(answer);
        }
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        if let Some(r) = self.reply.take() {
            let _ = r.try_send(None);
        }
    }
}

pub enum AgentEvent {
    Ask(Question),
    /// BlueZ withdrew its question (the device gave up).
    Cancel,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

struct AgentObject {
    on: Box<dyn Fn(AgentEvent) + Send + Sync>,
}

impl AgentObject {
    /// The device's name, asked of BlueZ on the connection the question
    /// came on, without waiting on it from the connection's own thread:
    /// a blocking call here (it was `status()`) is never answered, as the
    /// thread that would read the answer is the one waiting, and every
    /// question a device asked while pairing hung until BlueZ gave up
    /// (a phone's "does it show this number?"; found 2026-11-16).
    async fn name(conn: &zbus::Connection, device: &OwnedObjectPath) -> String {
        let asked = conn.call_method(Some(DEST), device.as_str(), Some("org.freedesktop.DBus.Properties"), "Get", &(DEVICE, "Alias")).await;
        asked.ok().and_then(|m| m.body().deserialize::<OwnedValue>().ok()).and_then(|v| String::try_from(v).ok()).filter(|n| !n.is_empty()).unwrap_or_else(|| "The device".to_owned())
    }

    /// Show something that needs no answer (a code to type on the device).
    async fn show(&self, conn: &zbus::Connection, device: &OwnedObjectPath, ask: Ask) {
        (self.on)(AgentEvent::Ask(Question { device: Self::name(conn, device).await, path: device.as_str().to_owned(), ask, reply: None }));
    }

    async fn ask(&self, conn: &zbus::Connection, device: &OwnedObjectPath, ask: Ask) -> std::result::Result<Option<String>, AgentError> {
        let (tx, rx) = async_channel::bounded(1);
        (self.on)(AgentEvent::Ask(Question { device: Self::name(conn, device).await, path: device.as_str().to_owned(), ask, reply: Some(tx) }));
        match rx.recv().await {
            Ok(Some(a)) => Ok(Some(a)),
            Ok(None) => Err(AgentError::Rejected("Rejected".into())),
            Err(_) => Err(AgentError::Canceled("Canceled".into())),
        }
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl AgentObject {
    fn release(&self) {}

    async fn request_pin_code(&self, device: OwnedObjectPath, #[zbus(connection)] conn: &zbus::Connection) -> std::result::Result<String, AgentError> {
        Ok(self.ask(conn, &device, Ask::EnterPin).await?.unwrap_or_default())
    }

    async fn display_pin_code(&self, device: OwnedObjectPath, pincode: String, #[zbus(connection)] conn: &zbus::Connection) {
        self.show(conn, &device, Ask::ShowPin(pincode)).await;
    }

    async fn request_passkey(&self, device: OwnedObjectPath, #[zbus(connection)] conn: &zbus::Connection) -> std::result::Result<u32, AgentError> {
        let a = self.ask(conn, &device, Ask::EnterPasskey).await?.unwrap_or_default();
        a.trim().parse().map_err(|_| AgentError::Rejected("Not a number".into()))
    }

    async fn display_passkey(&self, device: OwnedObjectPath, passkey: u32, entered: u16, #[zbus(connection)] conn: &zbus::Connection) {
        // Called again as each digit is typed; show it once.
        if entered == 0 {
            self.show(conn, &device, Ask::ShowPasskey(passkey)).await;
        }
    }

    async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32, #[zbus(connection)] conn: &zbus::Connection) -> std::result::Result<(), AgentError> {
        self.ask(conn, &device, Ask::Confirm(passkey)).await.map(|_| ())
    }

    async fn request_authorization(&self, device: OwnedObjectPath, #[zbus(connection)] conn: &zbus::Connection) -> std::result::Result<(), AgentError> {
        self.ask(conn, &device, Ask::Authorize).await.map(|_| ())
    }

    async fn authorize_service(&self, _device: OwnedObjectPath, _uuid: String) -> std::result::Result<(), AgentError> {
        // A paired, trusted device may use its services.
        Ok(())
    }

    fn cancel(&self) {
        (self.on)(AgentEvent::Cancel);
    }
}

/// A registered pairing agent; dropping it unregisters.
pub struct Agent {
    conn: &'static Connection,
    gone: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Register the agent with BlueZ, and as its default: the one asked
/// about a pairing nobody here started, as when a phone connected to
/// unpaired starts it itself ([`pair_phone`]: BlueZ said "No agent
/// available for request type 2" to Ben's iPhone, and pairing from its
/// side failed, with the agent registered for this process's own
/// pairings only).
fn announce_agent(conn: &Connection) -> Result<()> {
    let path = zvariant::ObjectPath::try_from(AGENT_PATH)?;
    bus::call::<_, ()>(conn, DEST, "/org/bluez", "org.bluez.AgentManager1", "RegisterAgent", &(path.clone(), "KeyboardDisplay"))?;
    bus::call::<_, ()>(conn, DEST, "/org/bluez", "org.bluez.AgentManager1", "RequestDefaultAgent", &(path,))
}

impl Agent {
    /// Register an agent, BlueZ's default while it's kept: for pairings
    /// this process starts and those a device starts. A BlueZ started
    /// again (an update; Olo Doctor changing how it starts) has forgotten
    /// it and says nothing: it's registered again with the new one, told
    /// by the bus (its name's new owner), not looked for.
    pub fn register(on: impl Fn(AgentEvent) + Send + Sync + 'static) -> Result<Agent> {
        let conn = bus::system()?;
        conn.object_server().at(AGENT_PATH, AgentObject { on: Box::new(on) })?;
        announce_agent(conn)?;
        let gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rule =
            zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.DBus")?.interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(0, DEST)?.build();
        let heard = zbus::blocking::MessageIterator::for_match_rule(rule, conn, None)?;
        let left = gone.clone();
        let _ = std::thread::Builder::new().name("bluetooth-agent".into()).spawn(move || {
            for m in heard.flatten() {
                if left.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let Ok((_, _, new)) = m.body().deserialize::<(String, String, String)>() else { continue };
                if new.is_empty() {
                    continue;
                }
                match announce_agent(conn) {
                    Ok(()) => tracing::info!("bluetooth: the pairing agent is registered with BlueZ started again"),
                    Err(e) => tracing::warn!("bluetooth: the pairing agent, with BlueZ started again: {e}"),
                }
            }
        });
        Ok(Agent { conn, gone })
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.gone.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Ok(path) = zvariant::ObjectPath::try_from(AGENT_PATH) {
            let _ = bus::call::<_, ()>(self.conn, DEST, "/org/bluez", "org.bluez.AgentManager1", "UnregisterAgent", &(path,));
        }
        let _ = self.conn.object_server().remove::<AgentObject, _>(AGENT_PATH);
    }
}

/// Rename a device as this computer knows it (BlueZ's alias).
pub fn set_alias(device: &str, name: &str) -> Result<()> {
    bus::set_property(bus::system()?, DEST, device, DEVICE, "Alias", name)
}

/// Call `changed` (on a thread of its own) once as it starts, and then
/// whenever the adapter or a paired device comes, goes, connects,
/// disconnects or is renamed, and as BlueZ starts and stops; a burst is
/// told once. Devices nearby that aren't paired aren't told, nor signal
/// strengths and other chatter while searching. Nothing is polled: the
/// thread sleeps until BlueZ says something. Read with
/// [`status_if_running`], which leaves a stopped BlueZ stopped.
pub fn watch(changed: impl Fn() + Send + 'static) -> Result<()> {
    watch_nearby(|| false, changed)
}

/// Like [`watch`], including devices that come into range, get a name
/// or go away while the Bluetooth panel is looking for them.
pub fn watch_nearby(looking: impl Fn() -> bool + Send + 'static, changed: impl Fn() + Send + 'static) -> Result<()> {
    let conn = zbus::blocking::connection::Builder::system()?.method_timeout(bus::ANSWER).build()?;
    watch_nearby_on(conn, looking, changed)
}

fn watch_nearby_on(conn: Connection, looking: impl Fn() -> bool + Send + 'static, changed: impl Fn() + Send + 'static) -> Result<()> {
    use zbus::{MatchRule, message::Type};
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    let messages = zbus::blocking::MessageIterator::from(&conn);
    let objects = MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface("org.freedesktop.DBus.ObjectManager")?.build();
    let props = MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.build();
    let owner = MatchRule::builder().msg_type(Type::Signal).sender("org.freedesktop.DBus")?.interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(0, DEST)?.build();
    dbus.add_match_rule(objects)?;
    dbus.add_match_rule(props)?;
    dbus.add_match_rule(owner)?;
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    // (Read first once it's followed, and always on the one thread: no
    // change is missed between the two, and none is told out of order.)
    std::thread::Builder::new().name("bluez-signals".into()).spawn(move || {
        let _keep = dbus;
        let mut heard = Heard::current(&conn);
        let _ = tx.send(());
        for m in messages.flatten() {
            if !heard.tells(&m, looking()) {
                continue;
            }
            if m.header().member().is_some_and(|name| name.as_str() == "NameOwnerChanged") {
                heard = Heard::current(&conn);
            }
            if tx.send(()).is_err() {
                return;
            }
        }
    })?;
    std::thread::Builder::new().name("bluez".into()).spawn(move || {
        while rx.recv().is_ok() {
            // Let a burst finish (a connection changes several properties).
            std::thread::sleep(std::time::Duration::from_millis(60));
            while rx.try_recv().is_ok() {}
            changed();
        }
    })?;
    Ok(())
}

/// Which of BlueZ's signals [`watch`] tells of.
#[derive(Default)]
struct Heard {
    /// The devices that came into range while it listened and aren't
    /// paired. While anything searches, or listens for broadcasts as the
    /// AirPods' service does ([`watch_apple`]), BlueZ makes one for each
    /// it hears and drops it half a minute later: told, they would wake
    /// every follower all day.
    nearby: HashSet<String>,
}

impl Heard {
    /// BlueZ doesn't send InterfacesAdded for devices it already knew
    /// when we subscribed. Seed the filter after installing the matches.
    fn current(conn: &Connection) -> Self {
        let mut heard = Self::default();
        if let Ok(Some(objects)) = objects_if_running(conn) {
            for (path, ifaces) in objects {
                if ifaces.get(DEVICE).is_some_and(|props| get(props, "Paired") == Some(false)) {
                    heard.nearby.insert(path.to_string());
                }
            }
        }
        heard
    }

    fn tells(&mut self, m: &zbus::Message, looking: bool) -> bool {
        const TOLD: &[&str] = &["Connected", "Paired", "Alias", "Name", "Icon", "Modalias", "Trusted", "Powered", "PowerState", "Discovering", "ServicesResolved"];
        let shown = |iface: &str| [ADAPTER, DEVICE, BATTERY].contains(&iface);
        if m.message_type() != zbus::message::Type::Signal {
            return false;
        }
        let (h, body) = (m.header(), m.body());
        match h.member().map(|m| m.as_str()) {
            Some("InterfacesAdded") => {
                let Ok((path, ifaces)) = body.deserialize::<(OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>)>() else { return false };
                match ifaces.get(DEVICE).map(|d| get(d, "Paired").unwrap_or(false)) {
                    Some(false) => _ = self.nearby.insert(path.to_string()),
                    Some(true) => _ = self.nearby.remove(path.as_str()),
                    None => {}
                }
                ifaces.keys().any(|i| shown(i)) && (looking || !self.nearby.contains(path.as_str()))
            }
            Some("InterfacesRemoved") => {
                let Ok((path, ifaces)) = body.deserialize::<(OwnedObjectPath, Vec<String>)>() else { return false };
                let nearby = if ifaces.iter().any(|i| i == DEVICE) { self.nearby.remove(path.as_str()) } else { self.nearby.contains(path.as_str()) };
                ifaces.iter().any(|i| shown(i)) && (looking || !nearby)
            }
            Some("PropertiesChanged") => {
                let Ok((iface, props, gone)) = body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() else { return false };
                let path = h.path().map(|p| p.as_str()).unwrap_or_default();
                if iface == DEVICE {
                    match get(&props, "Paired") {
                        Some(true) => _ = self.nearby.remove(path),
                        // Tell the tray to remove the row, then ignore
                        // changes to the unpaired device.
                        Some(false) if self.nearby.insert(path.to_owned()) => return true,
                        _ => {}
                    }
                }
                (looking || !self.nearby.contains(path)) && shown(&iface) && (iface == BATTERY || props.keys().chain(gone.iter()).any(|k| TOLD.contains(&k.as_str())))
            }
            // (BlueZ's own: the rule asks for no other's.)
            Some("NameOwnerChanged") => {
                self.nearby.clear();
                true
            }
            _ => false,
        }
    }
}

// ---- Apple's broadcasts --------------------------------------------------------

/// One of Apple's broadcasts heard: the address it came from (a private
/// one that changes, for AirPods), Apple's manufacturer data after the
/// company id, and how strong.
#[derive(Debug, Clone)]
pub struct Advert {
    pub address: String,
    pub data: Vec<u8>,
    pub rssi: Option<i16>,
}

/// What asks BlueZ to listen for one kind of Apple broadcast: its
/// AdvertisementMonitor1 (served at /org/olo/monitor/apple).
struct AppleMonitor {
    kind: u8,
}

#[zbus::interface(name = "org.bluez.AdvertisementMonitor1")]
impl AppleMonitor {
    fn release(&self) {}
    fn activate(&self) {}
    fn device_found(&self, _device: zvariant::ObjectPath<'_>) {}
    fn device_lost(&self, _device: zvariant::ObjectPath<'_>) {}
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "or_patterns".into()
    }
    /// Manufacturer data (0xff) starting, at 0, with Apple's company id
    /// (0x004C, little-endian) and the message's kind.
    #[zbus(property)]
    fn patterns(&self) -> Vec<(u8, u8, Vec<u8>)> {
        vec![(0, 0xff, vec![0x4c, 0x00, self.kind])]
    }
}

/// Listen, passively, for Apple's broadcasts of `kind` (0x07: AirPods'
/// proximity message) and tell `heard` each one, from BlueZ's thread.
/// `listening` gets None on success or the reason BlueZ couldn't listen.
/// BlueZ listens passively, with the controller filtering where it
/// can. Needs BlueZ's advertisement monitor (`bluetoothd --experimental`
/// on BlueZ 5.87): without it, an error that says so.
pub fn watch_apple(kind: u8, heard: impl Fn(Advert) + Send + 'static, listening: impl Fn(Option<String>) + Send + 'static) -> Result<()> {
    let root = "/org/olo/monitor";
    let conn =
        zbus::blocking::connection::Builder::system()?.method_timeout(bus::ANSWER).serve_at(root, zbus::fdo::ObjectManager)?.serve_at(format!("{root}/apple"), AppleMonitor { kind })?.build()?;
    let listen = zbus::blocking::connection::Builder::system()?.method_timeout(bus::ANSWER).build()?;
    apple_watch(conn, listen, kind, heard, listening)
}

const MONITOR: &str = "org.bluez.AdvertisementMonitorManager1";

fn register_apple(conn: &Connection, owner: &str) -> Result<String> {
    if owner.is_empty() {
        return Err(zbus::Error::Failure("BlueZ isn't running".into()));
    }
    let root = "/org/olo/monitor";
    let objects = bus::call(conn, owner, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &())?;
    let adapter = status_of(objects).adapter.ok_or_else(|| zbus::Error::Failure("no Bluetooth adapter".into()))?.path;
    let manager = conn.call_method(Some(owner), adapter.as_str(), Some(MONITOR), "RegisterMonitor", &(zvariant::ObjectPath::try_from(root)?,));
    if let Err(e) = manager {
        let unknown = matches!(&e, zbus::Error::MethodError(name, ..) if name.as_str().ends_with("UnknownMethod") || name.as_str().ends_with("UnknownInterface"));
        return Err(if unknown { zbus::Error::Failure("BlueZ's advertisement monitor is off (bluetoothd --experimental)".into()) } else { e });
    }
    Ok(adapter)
}

fn apple_watch(conn: Connection, listen: Connection, kind: u8, heard: impl Fn(Advert) + Send + 'static, listening: impl Fn(Option<String>) + Send + 'static) -> Result<()> {
    use zbus::{MatchRule, message::Type};
    const BUS: &str = "org.freedesktop.DBus";
    // Subscribe before asking who owns BlueZ. Register directly with
    // that owner so a stop never starts the service again.
    let dbus = zbus::blocking::fdo::DBusProxy::new(&listen)?;
    let messages = zbus::blocking::MessageIterator::from(&listen);
    dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(BUS)?.interface(BUS)?.member("NameOwnerChanged")?.arg(0, DEST)?.build())?;
    dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface("org.freedesktop.DBus.ObjectManager")?.build())?;
    dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.build())?;
    let mut owner = bus::call::<_, String>(&listen, BUS, "/org/freedesktop/DBus", BUS, "GetNameOwner", &(DEST,)).unwrap_or_default();
    // Where each device object came from (its Address), looked up once.
    let mut addresses: HashMap<String, String> = HashMap::new();
    let apple = move |props: &HashMap<String, OwnedValue>| -> Option<Vec<u8>> {
        let m = props.get("ManufacturerData")?;
        let map = HashMap::<u16, OwnedValue>::try_from(m.try_clone().ok()?).ok()?;
        let data = Vec::<u8>::try_from(map.get(&0x004c)?.try_clone().ok()?).ok()?;
        (data.first() == Some(&kind)).then_some(data)
    };
    std::thread::Builder::new().name("bluez-adverts".into()).spawn(move || {
        let _keep = dbus;
        let register = |owner: &str| {
            let result = register_apple(&conn, owner);
            listening(result.as_ref().err().map(ToString::to_string));
            result.ok()
        };
        let mut adapter = register(&owner);
        for m in messages.map_while(|m| m.ok()) {
            if m.message_type() != Type::Signal {
                continue;
            }
            let h = m.header();
            let sender = h.sender().map(|s| s.as_str());
            if sender == Some(BUS) && h.member().is_some_and(|m| m.as_str() == "NameOwnerChanged") {
                let Ok((name, old, new)) = m.body().deserialize::<(String, String, String)>() else { continue };
                if name == DEST && new != owner && (owner.is_empty() || old == owner) {
                    addresses.clear();
                    owner = new;
                    adapter = register(&owner);
                }
                continue;
            }
            if sender != Some(owner.as_str()) {
                continue;
            }
            let (path, props) = match h.member().map(|m| m.as_str()) {
                Some("InterfacesAdded") => {
                    let Ok((path, mut ifaces)) = m.body().deserialize::<(OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>)>() else { continue };
                    if adapter.is_none() && (ifaces.contains_key(ADAPTER) || ifaces.contains_key(MONITOR)) {
                        adapter = register(&owner);
                    }
                    let Some(props) = ifaces.remove(DEVICE) else { continue };
                    (path.to_string(), props)
                }
                Some("InterfacesRemoved") => {
                    let Ok((path, ifaces)) = m.body().deserialize::<(OwnedObjectPath, Vec<String>)>() else { continue };
                    if ifaces.iter().any(|i| i == DEVICE) {
                        addresses.remove(path.as_str());
                    }
                    if adapter.as_deref() == Some(path.as_str()) && ifaces.iter().any(|i| i == ADAPTER || i == MONITOR) {
                        addresses.clear();
                        adapter = register(&owner);
                    }
                    continue;
                }
                Some("PropertiesChanged") => {
                    let Some(path) = h.path().map(|p| p.to_string()) else { continue };
                    let Ok((iface, props, _)) = m.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() else { continue };
                    if iface != DEVICE {
                        continue;
                    }
                    (path, props)
                }
                _ => continue,
            };
            if adapter.is_none() {
                continue;
            }
            if let Some(address) = get::<String>(&props, "Address") {
                addresses.insert(path.clone(), address);
            }
            let Some(data) = apple(&props) else { continue };
            let address = match addresses.get(&path) {
                Some(a) => a.clone(),
                None => {
                    let got = listen
                        .call_method(Some(owner.as_str()), path.as_str(), Some("org.freedesktop.DBus.Properties"), "Get", &(DEVICE, "Address"))
                        .ok()
                        .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
                        .and_then(|v| String::try_from(v).ok());
                    let Some(a) = got else { continue };
                    addresses.insert(path.clone(), a.clone());
                    a
                }
            };
            let rssi = props.get("RSSI").and_then(|v| i16::try_from(v).ok());
            heard(Advert { address, data, rssi });
        }
        listening(Some("The Bluetooth connection closed.".into()));
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zvariant::Value;

    const PHONES: &str = "/org/bluez/hci0/dev_02_00_00_00_A1_01";
    const PASSER_BY: &str = "/org/bluez/hci0/dev_02_00_00_00_A1_02";

    /// A private bus switches BlueZ owners while the controller keeps
    /// its path. The new owner knows nothing about the previous monitor.
    #[test]
    fn a_new_bluez_owner_gets_the_apple_monitor_and_reused_paths_get_fresh_addresses() {
        use std::{os::unix::net::UnixStream, sync::mpsc, time::Duration};
        use zbus::blocking::connection::Builder;
        const GUARD: Duration = Duration::from_secs(10);
        const MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().build_message_iterator().unwrap());
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(GUARD).build().unwrap();
        let calls = server.join().unwrap();
        let peer = Connection::from(&calls);
        let (registered, registrations) = mpsc::channel();
        std::thread::spawn(move || {
            let server = Connection::from(&calls);
            for call in calls.map_while(|msg| msg.ok()) {
                let h = call.header();
                match h.member().unwrap().as_str() {
                    "AddMatch" | "RemoveMatch" => server.reply(&h, &()),
                    "GetNameOwner" => server.reply(&h, &":1.5"),
                    "GetManagedObjects" => {
                        let adapter = OwnedObjectPath::try_from("/org/bluez/hci0").unwrap();
                        let objects = Objects::from([(adapter, HashMap::from([(ADAPTER.into(), HashMap::new())]))]);
                        server.reply(&h, &objects)
                    }
                    "RegisterMonitor" => {
                        registered.send(h.destination().unwrap().to_string()).unwrap();
                        server.reply(&h, &())
                    }
                    "Get" => server.reply(&h, &Value::from("fresh")),
                    name => panic!("unexpected bus request {name}"),
                }
                .unwrap();
            }
        });
        let (reported, reports) = mpsc::channel();
        let (heard, broadcasts) = mpsc::channel();
        apple_watch(
            client.clone(),
            client,
            7,
            move |a| {
                let _ = heard.send(a.address);
            },
            move |why| {
                let _ = reported.send(why);
            },
        )
        .unwrap();
        assert_eq!(reports.recv_timeout(GUARD).unwrap(), None);
        let announce = |owner: &str, address: &str| {
            let data = HashMap::from([(0x004cu16, Value::from(vec![7u8, 1]))]);
            let props = HashMap::from([("Address", Value::from(address)), ("ManufacturerData", Value::from(data))]);
            let body = (zvariant::ObjectPath::try_from(PHONES).unwrap(), HashMap::from([(DEVICE, props)]));
            peer.send(&zbus::Message::signal("/", MANAGER, "InterfacesAdded").unwrap().sender(owner).unwrap().build(&body).unwrap()).unwrap();
            assert_eq!(broadcasts.recv_timeout(GUARD).unwrap(), address);
        };
        announce(":1.5", "original");
        let path = zvariant::ObjectPath::try_from(PHONES).unwrap();
        peer.send(&zbus::Message::signal("/", MANAGER, "InterfacesRemoved").unwrap().sender(":1.5").unwrap().build(&(path, vec![DEVICE])).unwrap()).unwrap();
        let data = Value::from(HashMap::from([(0x004cu16, Value::from(vec![7u8, 2]))]));
        let update = (DEVICE, HashMap::from([("ManufacturerData", data)]), Vec::<&str>::new());
        peer.send(&zbus::Message::signal(PHONES, "org.freedesktop.DBus.Properties", "PropertiesChanged").unwrap().sender(":1.5").unwrap().build(&update).unwrap()).unwrap();
        let reused = broadcasts.recv_timeout(GUARD).unwrap();
        let daemon = "org.freedesktop.DBus";
        let restart = zbus::Message::signal("/org/freedesktop/DBus", daemon, "NameOwnerChanged").unwrap().sender(daemon).unwrap().build(&(DEST, ":1.5", ":1.6")).unwrap();
        peer.send(&restart).unwrap();
        announce(":1.6", "after restart");
        assert_eq!(registrations.try_iter().collect::<Vec<_>>(), [":1.5", ":1.6"]);
        assert_eq!(reused, "fresh");
        peer.close().unwrap();
    }

    #[test]
    fn devices_already_nearby_do_not_wake_the_tray_until_paired() {
        use std::{os::unix::net::UnixStream, sync::mpsc, time::Duration};
        use zbus::blocking::connection::Builder;
        const GUARD: Duration = Duration::from_secs(10);
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().build_message_iterator().unwrap());
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(GUARD).build().unwrap();
        let calls = server.join().unwrap();
        let peer = Connection::from(&calls);
        std::thread::spawn(move || {
            let server = Connection::from(&calls);
            let mut stopped = true;
            for call in calls.map_while(|msg| msg.ok()) {
                let h = call.header();
                match h.member().unwrap().as_str() {
                    "AddMatch" | "RemoveMatch" => server.reply(&h, &()),
                    "GetManagedObjects" => {
                        assert!(h.primary().flags().contains(zbus::message::Flags::NoAutoStart));
                        if std::mem::take(&mut stopped) {
                            server.reply_error(&h, "org.freedesktop.DBus.Error.ServiceUnknown", &"stopped").unwrap();
                            continue;
                        }
                        let props = HashMap::from([("Paired".into(), OwnedValue::from(false))]);
                        let objects = Objects::from([(OwnedObjectPath::try_from(PASSER_BY).unwrap(), HashMap::from([(DEVICE.into(), props)]))]);
                        server.reply(&h, &objects)
                    }
                    name => panic!("unexpected request to the private bus {name}"),
                }
                .unwrap();
            }
        });
        assert!(objects_if_running(&client).unwrap().is_none());
        let (wake, updates) = mpsc::channel();
        watch_nearby_on(
            client,
            || false,
            move || {
                let _ = wake.send(());
            },
        )
        .unwrap();
        updates.recv_timeout(GUARD).unwrap();
        peer.send(&changed(PASSER_BY, DEVICE, "Name", "Nearby watch")).unwrap();
        assert_eq!(updates.recv_timeout(Duration::from_millis(300)), Err(mpsc::RecvTimeoutError::Timeout));
        peer.send(&changed(PASSER_BY, DEVICE, "Paired", true)).unwrap();
        updates.recv_timeout(GUARD).expect("pairing adds the watch to the menu");
        peer.send(&changed(PASSER_BY, DEVICE, "Paired", false)).unwrap();
        updates.recv_timeout(GUARD).expect("unpairing removes the watch");
        peer.send(&removed(PASSER_BY, DEVICE)).unwrap();
        assert_eq!(updates.recv_timeout(Duration::from_millis(300)), Err(mpsc::RecvTimeoutError::Timeout));
        peer.close().unwrap();
    }

    fn added(path: &str, iface: &str, paired: Option<bool>) -> zbus::Message {
        let props: HashMap<&str, Value> = paired.map(|p| ("Paired", p.into())).into_iter().collect();
        let path = zvariant::ObjectPath::try_from(path).unwrap();
        zbus::Message::signal("/", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded").unwrap().build(&(path, HashMap::from([(iface, props)]))).unwrap()
    }

    fn removed(path: &str, iface: &str) -> zbus::Message {
        let path = zvariant::ObjectPath::try_from(path).unwrap();
        zbus::Message::signal("/", "org.freedesktop.DBus.ObjectManager", "InterfacesRemoved").unwrap().build(&(path, vec![iface])).unwrap()
    }

    fn changed(path: &str, iface: &str, name: &str, value: impl Into<Value<'static>>) -> zbus::Message {
        zbus::Message::signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged").unwrap().build(&(iface, HashMap::from([(name, value.into())]), Vec::<&str>::new())).unwrap()
    }

    /// A device that only passes by wakes nobody, from its first broadcast
    /// to BlueZ dropping it, and all of it is told once it's paired.
    #[test]
    fn only_paired_devices_and_the_adapter_are_told() {
        let mut heard = Heard::default();
        let mut told = |m: zbus::Message| heard.tells(&m, false);
        assert!(told(added("/org/bluez/hci0", ADAPTER, None)));
        assert!(told(changed("/org/bluez/hci0", ADAPTER, "Powered", true)));
        // (Its hardware gone silent changes this alone.)
        assert!(told(changed("/org/bluez/hci0", ADAPTER, "PowerState", "off")));
        assert!(told(added(PHONES, DEVICE, Some(true))));
        assert!(told(changed(PHONES, DEVICE, "Connected", true)));
        assert!(told(added(PHONES, BATTERY, None)));
        assert!(told(changed(PHONES, BATTERY, "Percentage", 80u8)));
        assert!(!told(changed(PHONES, DEVICE, "RSSI", -60i16)));

        for _ in 0..2 {
            assert!(!told(added(PASSER_BY, DEVICE, Some(false))));
            assert!(!told(changed(PASSER_BY, DEVICE, "Name", "Somebody's Watch")));
            assert!(!told(changed(PASSER_BY, DEVICE, "Connected", true)));
            assert!(!told(added(PASSER_BY, BATTERY, None)));
            assert!(!told(removed(PASSER_BY, BATTERY)));
            assert!(!told(removed(PASSER_BY, DEVICE)));
        }

        assert!(!told(added(PASSER_BY, DEVICE, Some(false))));
        assert!(told(changed(PASSER_BY, DEVICE, "Paired", true)));
        assert!(told(changed(PASSER_BY, DEVICE, "Connected", true)));
        assert!(told(removed(PASSER_BY, DEVICE)));
        assert!(told(removed(PHONES, DEVICE)));
        assert!(told(removed("/org/bluez/hci0", ADAPTER)));
        // A search also lists unpaired devices. A signal strength
        // update alone still doesn't change anything the panel shows.
        assert!(heard.tells(&added(PASSER_BY, DEVICE, Some(false)), true));
        assert!(heard.tells(&changed(PASSER_BY, DEVICE, "Name", "Nearby phone"), true));
        assert!(!heard.tells(&changed(PASSER_BY, DEVICE, "RSSI", -60i16), true));
        assert!(heard.tells(&removed(PASSER_BY, DEVICE), true));
    }
}
