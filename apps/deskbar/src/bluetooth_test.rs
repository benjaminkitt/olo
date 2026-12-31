//! Deskbar's Bluetooth with a stand-in for BlueZ, on a system bus of the
//! test's own. The computer's adapter is never in reach.

use crate::{
    Msg,
    bluetooth::{Ask, Asks},
    power_test::{Broker, HANG_GUARD, SYSTEM, in_sandbox},
    status,
};
use olo_kit::words::tr;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, mpsc},
    task::{Poll, Waker},
};
use zbus::{
    message::Flags,
    zvariant::{ObjectPath, Value},
};

const ADAPTER: &str = "/org/bluez/hci0";
const HEADPHONES: &str = "/org/bluez/hci0/dev_02_00_00_00_A1_01";
const PASSER_BY: &str = "/org/bluez/hci0/dev_02_00_00_00_A1_02";

#[derive(Default)]
struct State {
    connected: bool,
    /// Its state was read, and whether the asking could have started it.
    reads: Vec<bool>,
    connects: usize,
    powered: Vec<bool>,
    /// How the device answers Connect, once the test says.
    answer: Option<Result<(), Refusal>>,
    waiting: Option<Waker>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum Refusal {
    #[zbus(error)]
    Bus(zbus::Error),
    Failed(String),
    InProgress(String),
}

type Shared = Arc<Mutex<State>>;
struct Objects(Shared);
struct Adapter(Shared);
struct Device(Shared, mpsc::Sender<()>);

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Objects {
    fn get_managed_objects(&self, #[zbus(header)] h: zbus::message::Header<'_>) -> HashMap<ObjectPath<'static>, HashMap<&'static str, HashMap<&'static str, Value<'static>>>> {
        let mut state = self.0.lock().unwrap();
        state.reads.push(!h.primary().flags().contains(Flags::NoAutoStart));
        let device = |name: &'static str, paired: bool, connected: bool| {
            HashMap::from([("org.bluez.Device1", HashMap::from([("Alias", name.into()), ("Paired", paired.into()), ("Connected", connected.into())]))])
        };
        [
            (ADAPTER, HashMap::from([("org.bluez.Adapter1", HashMap::from([("Powered", true.into())]))])),
            (HEADPHONES, device("Studio Headphones", true, state.connected)),
            (PASSER_BY, device("Somebody's Watch", false, false)),
        ]
        .into_iter()
        .map(|(path, ifaces)| (ObjectPath::from_static_str(path).unwrap(), ifaces))
        .collect()
    }
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn powered(&self) -> bool {
        self.0.lock().unwrap().powered.last().copied().unwrap_or(true)
    }

    #[zbus(property)]
    fn set_powered(&self, on: bool) {
        self.0.lock().unwrap().powered.push(on);
    }
}

#[zbus::interface(name = "org.bluez.Device1")]
impl Device {
    /// Takes as long as the test likes.
    async fn connect(&self) -> Result<(), Refusal> {
        self.0.lock().unwrap().connects += 1;
        self.1.send(()).unwrap();
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap();
            match state.answer.take() {
                Some(answer) => Poll::Ready(answer),
                None => {
                    state.waiting = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// BlueZ, started: what it was asked, and word of each Connect it gets.
fn bluez() -> (zbus::blocking::Connection, Shared, mpsc::Receiver<()>) {
    let state = Shared::default();
    let (tx, asked) = mpsc::channel();
    let conn = zbus::blocking::connection::Builder::address(SYSTEM)
        .unwrap()
        .serve_at("/", Objects(state.clone()))
        .unwrap()
        .serve_at(ADAPTER, Adapter(state.clone()))
        .unwrap()
        .serve_at(HEADPHONES, Device(state.clone(), tx))
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .build()
        .unwrap();
    (conn, state, asked)
}

fn answer(state: &Shared, how: Result<(), Refusal>) {
    let mut state = state.lock().unwrap();
    state.answer = Some(how);
    if let Some(w) = state.waiting.take() {
        w.wake();
    }
}

#[test]
#[ignore = "live: a stand-in BlueZ with olo-bus and bubblewrap"]
fn bluetooth_is_followed_and_asked_once() {
    if !in_sandbox("bluetooth", &[("OLO_REAL_SESSION", "1")]) {
        return;
    }
    let _bus = Broker::start(SYSTEM);
    let (tx, now) = mpsc::channel();
    status::watch_bluetooth(move |b| tx.send(b).unwrap());
    let now = || now.recv_timeout(HANG_GUARD).unwrap();
    assert_eq!(now(), None, "no BlueZ yet");

    let (conn, state, asked) = bluez();
    let b = now().expect("BlueZ started");
    assert_eq!((b.powered, b.devices.len(), b.devices[0].name.as_str(), b.devices[0].connected), (true, 1, "Studio Headphones", false));

    let mut asks = Asks::default();
    let connect = format!("connect {HEADPHONES}");
    let ask_on = |asks: &mut Asks, adapter: &status::Bluetooth, command: &str| {
        let (tx, rx) = mpsc::channel();
        asks.start(adapter, command, move |m| tx.send(m).unwrap());
        rx
    };
    let ask = |asks: &mut Asks, command: &str| ask_on(asks, &b, command);
    let answered = |rx: mpsc::Receiver<Msg>| match rx.recv_timeout(HANG_GUARD).unwrap() {
        Msg::BluetoothAnswer(a) => a,
        _ => panic!("not BlueZ's answer"),
    };
    // What the person is told: the notice's title, and the device in it.
    let told = |asks: &mut Asks, rx| asks.finish(answered(rx), Some(&b)).map(|n| (n.summary, n.body));

    // Clicked again while it connects: nothing more is asked, and nothing
    // is said to have failed.
    let first = ask(&mut asks, &connect);
    asked.recv_timeout(HANG_GUARD).unwrap();
    let nobody = |rx: mpsc::Receiver<Msg>| matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert!(nobody(ask(&mut asks, &connect)), "asked again while it connects");
    assert_eq!(asks.about(&b, HEADPHONES), Some(Ask::Connect));
    answer(&state, Ok(()));
    assert_eq!(told(&mut asks, first), None);
    assert_eq!((asks.about(&b, HEADPHONES), state.lock().unwrap().connects), (None, 1));
    state.lock().unwrap().connected = true;
    let changed = ("org.bluez.Device1", HashMap::from([("Connected", Value::from(true))]), Vec::<&str>::new());
    conn.emit_signal(None::<&str>, HEADPHONES, "org.freedesktop.DBus.Properties", "PropertiesChanged", &changed).unwrap();
    assert!(now().is_some_and(|b| b.devices[0].connected));

    // Out of reach: that is said. On its way by itself: it isn't.
    let failed = (tr("The device didn’t connect.").to_owned(), "Studio Headphones".to_owned());
    for (refusal, said) in [(Refusal::Failed("br-connection-page-timeout".into()), Some(failed)), (Refusal::InProgress("Operation already in progress".into()), None)] {
        let rx = ask(&mut asks, &connect);
        asked.recv_timeout(HANG_GUARD).unwrap();
        answer(&state, Err(refusal));
        assert_eq!(told(&mut asks, rx), said);
    }

    // Bluetooth turned off while it connects ends that, and nobody is told
    // it failed.
    let connecting = ask(&mut asks, &connect);
    asked.recv_timeout(HANG_GUARD).unwrap();
    let off = ask(&mut asks, "off");
    assert_eq!(told(&mut asks, off), None);
    answer(&state, Err(Refusal::Failed("br-connection-unknown".into())));
    assert_eq!(told(&mut asks, connecting), None);
    // What isn't the menu's asks for nothing.
    assert!(nobody(ask(&mut asks, "sideways")));
    assert_eq!(state.lock().unwrap().powered, [false]);

    // Deskbar switches to a second controller at hci0, then back
    // to the first. Turning off the second must not hide a failure
    // on the first.
    let connecting = ask(&mut asks, &connect);
    asked.recv_timeout(HANG_GUARD).unwrap();
    let mut replacement = b.clone();
    replacement.adapter_address = "02:00:00:00:AA:02".into();
    let off = answered(ask_on(&mut asks, &replacement, "off"));
    assert!(asks.finish(off, Some(&replacement)).is_none());
    answer(&state, Err(Refusal::Failed("br-connection-page-timeout".into())));
    assert_eq!(told(&mut asks, connecting), Some((tr("The device didn’t connect.").to_owned(), "Studio Headphones".to_owned())));

    // BlueZ stopped: no icon, and no read that would start it again.
    drop(conn);
    while now().is_some() {}
    let reads = state.lock().unwrap().reads.clone();
    assert!(!reads.is_empty() && reads.iter().all(|starts| !starts), "{reads:?}");
}

// Deskbar's demo answers without contacting the computer's Bluetooth adapter.
fn refusing_adapter(test: impl FnOnce(status::Bluetooth, String)) {
    let home = crate::test_dir::new("deskbar-bt-");
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_BLUETOOTH_DEMO", "refusing");
    })
    .is_some()
    {
        return;
    }
    let b = status::Bluetooth {
        adapter: ADAPTER.into(),
        adapter_address: "02:00:00:00:AA:01".into(),
        powered: true,
        not_answering: false,
        devices: vec![status::BluetoothDevice { path: HEADPHONES.into(), address: String::new(), name: "Studio".into(), connected: false, battery: None }],
    };
    let menu = crate::bluetooth::menu(&b, &Asks::default(), &Default::default());
    let action = menu.find_action("bluetooth:off").unwrap();
    let command = action.popup_command.as_ref().unwrap_or(&action.command);
    test(b, command.strip_prefix("bluetooth:").unwrap().into());
}

#[test]
fn the_bluetooth_menu_uses_current_levels_while_airpods_reconnect() {
    use olo_protocol::airpods::{AirPods, AirPodsState, Charge};
    let address = "02:00:00:00:A1:01";
    let mut b = status::Bluetooth {
        adapter: ADAPTER.into(),
        adapter_address: "02:00:00:00:AA:01".into(),
        powered: true,
        not_answering: false,
        devices: vec![status::BluetoothDevice { path: HEADPHONES.into(), address: address.into(), name: "Studio".into(), connected: true, battery: Some(75) }],
    };
    let mut pods = AirPodsState {
        devices: vec![AirPods { address: address.into(), path: HEADPHONES.into(), nearby: true, left: Some(Charge { percent: 31, charging: false }), ..Default::default() }],
        ..Default::default()
    };
    let shown = |b: &status::Bluetooth, pods: &AirPodsState| {
        let menu = crate::bluetooth::menu(b, &Asks::default(), pods);
        menu.find_action(&format!("bluetooth:disconnect {HEADPHONES}")).unwrap().detail.as_ref().map(|d| d.prefix.to_string())
    };
    assert_eq!(shown(&b, &pods).as_deref(), Some("75%"));
    b.devices[0].battery = None;
    pods.devices[0].connected = true;
    assert_eq!(shown(&b, &pods), None);
    pods.devices[0].linked = true;
    pods.devices[0].left.as_mut().unwrap().percent = 68;
    assert_eq!(shown(&b, &pods).as_deref(), Some("68%"));
}

#[test]
fn a_bluetooth_menu_cannot_turn_off_a_replacement_adapter() {
    refusing_adapter(|mut b, off| {
        let mut asks = Asks::default();
        b.adapter = "/org/bluez/hci1".into();
        b.devices.clear();
        for command in [off, format!("connect {HEADPHONES}")] {
            let (tx, rx) = mpsc::channel();
            asks.start(&b, &command, move |m| {
                let _ = tx.send(m);
            });
            assert!(matches!(rx.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected)), "Deskbar sent {command}");
        }
    });
}

#[test]
fn a_bluetooth_menu_cannot_disconnect_devices_on_a_reused_adapter_path() {
    refusing_adapter(|mut b, power_off| {
        b.devices[0].connected = true;
        let menu = crate::bluetooth::menu(&b, &Asks::default(), &Default::default());
        let row = menu.find_action(&format!("bluetooth:disconnect {HEADPHONES}")).unwrap();
        let disconnect = row.popup_command.as_ref().unwrap_or(&row.command).strip_prefix("bluetooth:").unwrap();
        let mut replacement = b.clone();
        replacement.adapter_address = "02:00:00:00:AA:02".into();
        for command in [power_off.as_str(), disconnect] {
            let choose = |now: &status::Bluetooth| {
                let (tx, rx) = mpsc::channel();
                Asks::default().start(now, command, move |message| tx.send(message).unwrap());
                rx.recv_timeout(HANG_GUARD)
            };
            assert!(matches!(choose(&b), Ok(Msg::BluetoothAnswer(_))), "the original adapter should get {command}");
            assert!(matches!(choose(&replacement), Err(mpsc::RecvTimeoutError::Disconnected)), "the replacement received {command}");
        }
    });
}

fn refused(asks: &mut Asks, b: &status::Bluetooth, command: &str) -> crate::bluetooth::Answer {
    let (tx, rx) = mpsc::channel();
    asks.start(b, command, move |m| tx.send(m).unwrap());
    let Ok(Msg::BluetoothAnswer(answer)) = rx.recv_timeout(HANG_GUARD) else { panic!("expected Bluetooth reply to {command}") };
    answer
}

#[test]
fn a_replacement_adapter_can_connect_before_the_old_one_answers() {
    refusing_adapter(|b, _| {
        let mut asks = Asks::default();
        let connect = format!("connect {HEADPHONES}");
        let first = refused(&mut asks, &b, &connect);
        let mut replacement = b.clone();
        replacement.adapter_address = "02:00:00:00:AA:02".into();
        replacement.devices[0].name = "Office".into();
        assert_eq!(crate::bluetooth::dots(&b, &asks), Some(false));
        assert_eq!(crate::bluetooth::dots(&replacement, &asks), None);
        let menu = crate::bluetooth::menu(&replacement, &asks, &Default::default());
        assert!(menu.find_action(&format!("bluetooth:{connect}")).unwrap().enabled);

        // The new controller answers first. A late answer from the
        // original one must leave the retry on the new one alone.
        let second = refused(&mut asks, &replacement, &connect);
        assert_eq!(asks.finish(second, Some(&replacement)).unwrap().body, "Office");
        let retry = refused(&mut asks, &replacement, &connect);
        assert!(asks.finish(first, Some(&replacement)).is_none());
        assert_eq!(crate::bluetooth::dots(&replacement, &asks), Some(false));
        assert_eq!(asks.finish(retry, Some(&replacement)).unwrap().body, "Office");
    });
}

#[test]
fn an_old_power_reply_does_not_report_failure_on_the_new_adapter() {
    refusing_adapter(|b, off| {
        let mut asks = Asks::default();
        let power = refused(&mut asks, &b, &off);
        let mut replacement = b.clone();
        replacement.adapter_address = "02:00:00:00:AA:02".into();
        let menu = crate::bluetooth::menu(&replacement, &asks, &Default::default());
        assert!(asks.finish(power, Some(&replacement)).is_none());
        assert!(menu.find_action("bluetooth:off").unwrap().enabled);
    });
}

#[test]
fn failing_to_turn_bluetooth_off_does_not_hide_a_connection_failure() {
    refusing_adapter(|b, off| {
        let mut asks = Asks::default();
        let headphones = refused(&mut asks, &b, &format!("connect {HEADPHONES}"));
        let power = refused(&mut asks, &b, &off);
        assert!(asks.finish(power, Some(&b)).is_some());
        assert_eq!(asks.finish(headphones, Some(&b)).unwrap().body, "Studio");
    });
}

/// The adapter is the person's: an agent's screen and a test session have
/// the same system bus, and leave it alone.
#[test]
#[ignore = "live: a stand-in BlueZ with olo-bus and bubblewrap"]
fn bluetooth_is_the_persons_own_sessions() {
    for (name, vars) in [("screen", &[("OLO_REAL_SESSION", "1"), ("OLO_SCREEN", "agent")][..]), ("session", &[])] {
        if in_sandbox(name, vars) {
            let _bus = Broker::start(SYSTEM);
            let (_bluez, state, _) = bluez();
            let (tx, now) = mpsc::channel();
            status::watch_bluetooth(move |b| tx.send(b).unwrap());
            assert!(now.recv_timeout(HANG_GUARD).is_err_and(|e| e == mpsc::RecvTimeoutError::Disconnected));
            assert!(state.lock().unwrap().reads.is_empty());
            return;
        }
    }
}
