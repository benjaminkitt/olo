//! Doctor's Start and Undo against private systemd and NetworkManager names.

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use olo_system::network::health::{self, Action, Confidence, Issue, Request};
use zbus::{blocking::connection::Builder, fdo};
use zvariant::OwnedObjectPath;

const NM: &str = "org.freedesktop.NetworkManager";
const UNIT: &str = "NetworkManager.service";
const BOOT: &str = "11111111-1111-4111-8111-111111111111";
const NEXT_BOOT: &str = "22222222-2222-4222-8222-222222222222";

#[derive(Clone, Copy, Debug)]
struct Properties {
    load: &'static str,
    file: &'static str,
    state: &'static str,
    path: &'static str,
    id: u8,
}

const STOPPED: Properties = Properties { load: "loaded", file: "enabled", state: "inactive", path: "/usr/lib/systemd/system/NetworkManager.service", id: 0 };
const MISSING: Properties = Properties { load: "not-found", file: "", path: "", ..STOPPED };

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Normal,
    Cancel,
    NoOwner,
    Replaced,
    StillRunning,
}

struct Machine {
    service: Properties,
    networkd: Properties,
    outcome: Outcome,
    calls: Vec<&'static str>,
}

type Shared = Arc<Mutex<Machine>>;

struct Unit(Shared, fn(&Machine) -> Properties);

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn load_state(&self) -> &'static str {
        (self.1)(&self.0.lock().unwrap()).load
    }

    #[zbus(property)]
    fn unit_file_state(&self) -> &'static str {
        (self.1)(&self.0.lock().unwrap()).file
    }

    #[zbus(property)]
    fn active_state(&self) -> &'static str {
        (self.1)(&self.0.lock().unwrap()).state
    }

    #[zbus(property)]
    fn fragment_path(&self) -> &'static str {
        (self.1)(&self.0.lock().unwrap()).path
    }

    #[zbus(property, name = "InvocationID")]
    fn invocation_id(&self) -> Vec<u8> {
        let mut m = self.0.lock().unwrap();
        let id = (self.1)(&m).id;
        // A new invocation takes over after systemd replies with the first ID.
        if m.outcome == Outcome::Replaced && id == 1 {
            m.service.id = 2;
        }
        vec![id; 16]
    }
}

struct Manager {
    state: Shared,
    nm: zbus::Connection,
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn load_unit(&self, name: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(match name {
            UNIT => "/unit/nm",
            "systemd-networkd.service" => "/unit/networkd",
            _ => "/unit/missing",
        })
        .unwrap()
    }

    async fn start_unit(&self, name: &str, mode: &str) -> fdo::Result<OwnedObjectPath> {
        let outcome = {
            let mut m = self.state.lock().unwrap();
            m.calls.push("start");
            if (name, mode) != (UNIT, "fail") || m.outcome == Outcome::Cancel {
                return Err(fdo::Error::AccessDenied("Canceled".into()));
            }
            m.service.state = "active";
            m.service.id = 1;
            m.outcome
        };
        if !matches!(outcome, Outcome::NoOwner | Outcome::Replaced) {
            self.nm.request_name(NM).await.map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        // The completed job is already gone when Doctor checks it.
        Ok(OwnedObjectPath::try_from("/job/1").unwrap())
    }

    async fn stop_unit(&self, name: &str, mode: &str) -> fdo::Result<OwnedObjectPath> {
        {
            let mut m = self.state.lock().unwrap();
            m.calls.push("stop");
            if (name, mode) != (UNIT, "fail") {
                return Err(fdo::Error::InvalidArgs("Unexpected job".into()));
            }
            if m.outcome == Outcome::StillRunning {
                return Ok(OwnedObjectPath::try_from("/job/2").unwrap());
            }
            m.service.state = "inactive";
            m.service.id = 0;
        }
        self.nm.release_name(NM).await.map_err(|e| fdo::Error::Failed(e.to_string()))?;
        Ok(OwnedObjectPath::try_from("/job/2").unwrap())
    }
}

struct Offline;

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Offline {
    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![]
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        vec![]
    }
}

fn private_system(check: impl FnOnce(&Shared, &Path)) {
    super::isolated(&[], || {
        let address = std::env::var("OLO_NM_BUS").unwrap();
        let root = std::env::var_os("OLO_NET_ROOT").unwrap();
        let boot = Path::new(&root).join("proc/sys/kernel/random/boot_id");
        std::fs::create_dir_all(boot.parent().unwrap()).unwrap();
        std::fs::write(&boot, BOOT).unwrap();
        let state = Arc::new(Mutex::new(Machine { service: STOPPED, networkd: MISSING, outcome: Outcome::Normal, calls: vec![] }));
        let builder = || Builder::address(address.as_str()).unwrap().method_timeout(super::GUARD);
        let nm = builder().serve_at("/org/freedesktop/NetworkManager", Offline).unwrap().build().unwrap();
        let manager = Manager { state: state.clone(), nm: nm.inner().clone() };
        let _systemd = builder()
            .name("org.freedesktop.systemd1")
            .unwrap()
            .serve_at("/org/freedesktop/systemd1", manager)
            .unwrap()
            .serve_at("/unit/nm", Unit(state.clone(), |m| m.service))
            .unwrap()
            .serve_at("/unit/networkd", Unit(state.clone(), |m| m.networkd))
            .unwrap()
            .serve_at("/unit/missing", Unit(state.clone(), |_| MISSING))
            .unwrap()
            .build()
            .unwrap();
        check(&state, &boot);
    });
}

fn start_request() -> Request {
    let view = health::scan();
    assert!(!view.available);
    let [problem] = view.problems.as_slice() else { panic!("expected one service problem, got {:?}", view.problems) };
    assert_eq!((problem.issue, problem.confidence), (Issue::ManagerUnavailable, Confidence::Confirmed));
    let request = problem.request().expect("offer Start");
    assert_eq!(request.action, Action::StartManager);
    assert_eq!(&health::recheck(&request).unwrap(), problem);
    request
}

#[test]
fn only_an_expected_service_can_be_started_after_confirmation() {
    private_system(|state, boot| {
        let request = start_request();
        for (service, networkd) in [
            (MISSING, MISSING),
            (Properties { file: "disabled", ..STOPPED }, MISSING),
            (Properties { load: "masked", file: "masked", ..STOPPED }, MISSING),
            (Properties { path: "", ..STOPPED }, MISSING),
            (Properties { state: "active", id: 3, ..STOPPED }, MISSING),
            (STOPPED, Properties { path: "/unit/networkd", ..STOPPED }),
            (STOPPED, Properties { file: "disabled", state: "active", path: "/unit/networkd", id: 2, ..STOPPED }),
        ] {
            {
                let mut m = state.lock().unwrap();
                m.service = service;
                m.networkd = networkd;
            }
            assert!(health::scan().problems.iter().all(|p| p.request().is_none()), "{service:?} with {networkd:?}");
            assert!(health::start_manager(&request).is_err());
        }
        state.lock().unwrap().networkd = MISSING;
        state.lock().unwrap().service.path = "/etc/systemd/system/NetworkManager.service";
        assert!(health::start_manager(&request).is_err());
        state.lock().unwrap().service = STOPPED;
        std::fs::write(boot, NEXT_BOOT).unwrap();
        assert!(health::start_manager(&request).is_err());
        assert!(state.lock().unwrap().calls.is_empty());

        state.lock().unwrap().outcome = Outcome::Cancel;
        assert!(health::start_manager(&start_request()).is_err());
        assert_eq!(state.lock().unwrap().calls, ["start"]);
        assert!(!health::scan().available);
    });
}

#[test]
fn undo_checks_the_boot_the_invocation_and_the_result_of_stopping() {
    private_system(|state, boot| {
        state.lock().unwrap().service.state = "failed";
        let request = start_request();
        let record = health::start_manager(&request).unwrap();
        let scan = health::scan();
        assert!(scan.available && scan.devices.is_empty() && scan.problems.is_empty());
        assert!(health::manager_unchanged(&record));
        assert!(health::start_manager(&request).is_err());

        std::fs::write(boot, NEXT_BOOT).unwrap();
        assert!(!health::manager_unchanged(&record));
        assert!(health::undo_manager(&record).is_err());
        std::fs::write(boot, BOOT).unwrap();
        for id in [0, 2] {
            state.lock().unwrap().service.id = id;
            assert!(!health::manager_unchanged(&record));
            assert!(health::undo_manager(&record).is_err());
        }
        assert_eq!(state.lock().unwrap().calls, ["start"]);

        state.lock().unwrap().service.id = 1;
        state.lock().unwrap().outcome = Outcome::StillRunning;
        assert!(health::undo_manager(&record).is_err());
        assert!(health::scan().available);
        state.lock().unwrap().outcome = Outcome::Normal;
        health::undo_manager(&record).unwrap();
        assert!(!health::scan().available);
        assert!(health::undo_manager(&record).is_err());
        assert_eq!(state.lock().unwrap().calls, ["start", "stop", "stop"]);
    });
}

#[test]
fn an_unverified_start_rolls_back_only_the_invocation_it_started() {
    private_system(|state, _| {
        state.lock().unwrap().outcome = Outcome::NoOwner;
        assert!(health::start_manager(&start_request()).is_err());
        assert_eq!(state.lock().unwrap().calls, ["start", "stop"], "systemd started the unit but NetworkManager never appeared");
        assert_eq!(state.lock().unwrap().service.state, "inactive");

        state.lock().unwrap().outcome = Outcome::Replaced;
        assert!(health::start_manager(&start_request()).is_err());
        assert_eq!(state.lock().unwrap().calls, ["start", "stop", "start"]);
        assert_eq!(state.lock().unwrap().service.id, 2);
    });
}
